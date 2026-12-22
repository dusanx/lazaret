//! Running a machine in the foreground: hypervisor, network gateway, guest log.
//! Ctrl-C (or SIGTERM, SIGHUP) asks the guest to power off; a second one kills it.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use rustix::io::{FdFlags, fcntl_setfd};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::cache::{self, Runtime};
use crate::config::{PortMap, Size};
use crate::machine::{Lock, Machine};
use crate::maps::{self, Active};
use crate::{control, disk, host, paths, sync};
use lazaret_gateway::firewall::Firewall;

const READY_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
pub const POLL: Duration = Duration::from_millis(100);
const READY_LINE: &str = "lazaret-init: ready";
/// Sparse: costs only what the synced folders use.
const MAPS_DISK_SIZE: u64 = 64 << 30;

/// Which maps a run syncs: those named (or HOST:GUEST folders), none, or the ones marked
/// start = true.
pub struct MapChoice {
    pub names: Vec<String>,
    pub none: bool,
}

/// Settings for this start only, instead of machine.toml's.
pub struct Overrides {
    pub cpus: Option<u32>,
    pub memory: Option<Size>,
    pub ports: Option<Vec<PortMap>>,
    pub nested: Option<bool>,
}

impl Overrides {
    /// The flags, as status shows them: "--cpus 8 --no-ports".
    fn text(&self, choice: &MapChoice) -> String {
        let mut out: Vec<String> = Vec::new();
        if let Some(n) = self.cpus {
            out.push(format!("--cpus {n}"));
        }
        if let Some(s) = self.memory {
            out.push(format!("--memory-gb {}", s.gb()));
        }
        match &self.ports {
            Some(p) if p.is_empty() => out.push("--no-ports".into()),
            Some(p) => out.extend(p.iter().map(|p| format!("--port {p}"))),
            None => {}
        }
        match self.nested {
            Some(true) => out.push("--nested".into()),
            Some(false) => out.push("--no-nested".into()),
            None => {}
        }
        if choice.none {
            out.push("--no-maps".into());
        }
        out.extend(choice.names.iter().map(|n| format!("--map {n}")));
        out.join(" ")
    }
}

pub fn run(m: &Machine, choice: MapChoice, over: Overrides) -> Result<ExitCode, String> {
    let mut config = m.load()?;
    let started_with = over.text(&choice);
    config.cpus = over.cpus.unwrap_or(config.cpus);
    config.memory = over.memory.unwrap_or(config.memory);
    config.ports = over.ports.unwrap_or(config.ports);
    config.nested = over.nested.unwrap_or(config.nested);
    let (names, adhoc) = maps::select(m, &mut config, &choice.names, choice.none)?;
    config.check()?;
    host::check_fits(&config)?;
    let active = maps::resolve(m, &config, &names)?;
    let runtime = Runtime::find()?;
    let lock = m.lock()?.ok_or_else(|| {
        format!(
            "{} is already running. Use 'lazaret attach {}', or stop it first.",
            m.display(),
            m.cli_arg()
        )
    })?;
    let _map_locks = maps::lock(m, &active)?;
    step(&format!("Starting {}", m.short_name()));
    if config.disks.old_system.is_some() || config.disks.old_home.is_some() {
        say(&format!(
            "Note: system-gb and home-gb in machine.toml are no longer used.\n\
             To see or change disk sizes: lazaret resize {}",
            m.cli_arg()
        ));
    }
    let base = m.base_disk();
    if !base.is_file() {
        let hash = m.base()?;
        say(&format!(
            "Copying base {} into {} (once; the machine folder is then a complete backup)",
            cache::short(&hash),
            m.display()
        ));
        crate::machine::copy_base(m, &hash).map_err(|e| {
            format!(
                "{e}\nIf the base build changed since, 'lazaret reset {}' moves the machine to the\n\
                 current base (discards installed packages; /home is kept).",
                m.cli_arg()
            )
        })?;
    }
    if m.ensure_firewall()? {
        say(&format!(
            "Created {}: domains it doesn't list are asked about.",
            paths::tilde(&m.firewall_path())
        ));
    }
    let nested = std::path::Path::new(lazaret_proto::GUEST_MARKER).exists();
    let bindings = Arc::new(crate::secrets::bindings(
        &config.credentials,
        nested,
        config.credential_requests_per_minute,
    )?);
    let rt = m.runtime_dir()?;
    let socket = m.socket()?;
    let disks = [
        base.clone(),
        m.system_disk(),
        m.home_disk(),
        m.swap_disk(),
        m.maps_disk(),
    ];
    // The hypervisor's options use ',' and '=' as separators.
    for p in disks.iter().chain([&socket, &m.serial_log()]) {
        if p.to_string_lossy().contains([',', '=']) {
            return Err(format!(
                "paths with ',' or '=' are not supported: {}",
                p.display()
            ));
        }
    }
    for p in [m.system_disk(), m.home_disk()] {
        if !p.is_file() {
            return Err(format!("missing disk {}", p.display()));
        }
    }
    // Everything after this point is cleaned up below, also on errors.
    let result = (|| -> Result<ExitCode, String> {
        clear_dir(&rt);
        let _ = fs::write(rt.join("started-with"), &started_with);
        // Which host folder each map syncs, for attach and shell (ad-hoc maps are not in
        // machine.toml), and for 'lazaret accept' after the run.
        let lines: String = active
            .iter()
            .map(|a| format!("{}\t{}\n", a.name, a.host.display()))
            .collect();
        let _ = fs::write(rt.join("maps"), lines);
        let folders: String = active
            .iter()
            .map(|a| {
                format!(
                    "{}\t{}\t{}\n",
                    a.name,
                    a.host.display(),
                    maps::guest_display(&a.guest)
                )
            })
            .collect();
        let _ = fs::write(rt.join(crate::machine::RUN_FOLDERS), folders);
        for a in active.iter().filter(|a| adhoc.contains(&a.name)) {
            maps::remember_adhoc(m, a)?;
        }

        // Swap holds pieces of guest memory: new for every start, removed after.
        let _ = fs::remove_file(m.swap_disk());
        let swap = config.disks.swap != Size(0);
        if swap {
            disk::create_swap(&m.swap_disk(), config.disks.swap.0)?;
        }
        let stamp = maps::stamp();
        // Left by a run that ended without a final sync: keep it, never reuse it.
        if m.maps_disk().exists() {
            keep_unsynced(m, &stamp);
        }
        if !active.is_empty() {
            disk::create_ext4(&m.maps_disk(), MAPS_DISK_SIZE)?;
        }
        let _ = fs::remove_file(m.serial_log());

        let terminal = crate::ask::interactive();
        let dialog = crate::ask::dialog();
        let can_ask = terminal || dialog.is_some();
        let firewall = Arc::new(Firewall::open(m.firewall_path(), can_ask)?);
        let _keys = terminal.then(crate::ask::single_keys);

        let rows = crate::machine::machine_rows(&config);
        let _ = fs::write(rt.join(crate::machine::RUN_SETTINGS), rows.join("\n"));
        show_plan(m, rows, &active, can_ask);
        raise_open_files();
        {
            let socket = socket.clone();
            let firewall = Arc::clone(&firewall);
            let bindings = Arc::clone(&bindings);
            thread::spawn(move || {
                if let Err(e) = lazaret_gateway::serve(&socket, firewall, bindings) {
                    say(&format!("gateway: {e}"));
                }
            });
        }
        if can_ask {
            let name = m.short_name();
            let firewall = Arc::clone(&firewall);
            thread::spawn(move || crate::ask::serve(firewall, name, terminal, dialog));
        }
        let stop_requests = stop_signals()?;

        let mut cmd = hypervisor(
            m,
            &runtime,
            &cmdline(config.nested),
            config.cpus,
            config.memory,
            config.nested,
        )?;
        cmd.arg("--disk")
            .arg(disk_arg(&base, "base", ",readonly=on,sparse=off"))
            .arg(disk_arg(&m.system_disk(), "system", ""))
            .arg(disk_arg(&m.home_disk(), "home", ""));
        if swap {
            cmd.arg(disk_arg(&m.swap_disk(), "swap", ""));
        }
        if !active.is_empty() {
            cmd.arg(disk_arg(&m.maps_disk(), "maps", ""));
        }
        cmd.arg("--vsock")
            .arg(format!("cid=3,socket={}", socket.display()));
        let mut child = spawn(cmd, &lock)?;
        let _ = fs::write(rt.join("vm.pid"), format!("{}\n", child.id()));
        let started = Instant::now();

        say("\nGuest log (kernel and init):");
        let done = Arc::new(AtomicBool::new(false));
        let read = Arc::new(AtomicU64::new(0));
        let mut tail = Some({
            let (log, done, read) = (m.serial_log(), Arc::clone(&done), Arc::clone(&read));
            thread::spawn(move || tail_log(&log, &done, &read))
        });
        let ready = wait_ready(&mut child, &m.serial_log(), &stop_requests);
        let result = match ready {
            Ready::Yes => {
                keep_time(socket.clone());
                let setup = crate::secrets::guest_setup(&config.credentials);
                if !setup.is_empty()
                    && let Err(e) = crate::control::setup(&socket, setup)
                {
                    say(&format!(
                        "\x1b[33mcredentials: the guest's setup failed ({e}); tools there \
                         won't find the endpoint\x1b[0m"
                    ));
                }
                crate::forward::start(&socket, &config.ports);
                let session = if active.is_empty() {
                    None
                } else {
                    match sync::begin(&socket, &rt, m, &active) {
                        Ok(s) => s,
                        Err(e) => {
                            say(&format!(
                                "\x1b[33msync: {e}; folders are not synced in this run\x1b[0m"
                            ));
                            None
                        }
                    }
                };
                // Ready for attach and shell once every folder's first copy is in place, and
                // shown after the guest log so far.
                let mut waiting = true;
                let serial = m.serial_log();
                let mut tick = || {
                    let shown =
                        disk::apparent(&serial).is_none_or(|n| read.load(Ordering::SeqCst) >= n);
                    if waiting && shown && !sync::states(&rt).iter().any(|(_, s)| sync::copying(s))
                    {
                        waiting = false;
                        boot_script(m, &socket);
                        banner(m);
                    }
                };
                run_until_stopped(
                    &mut child,
                    &socket,
                    &stop_requests,
                    session.as_ref(),
                    &m.short_name(),
                    &mut tick,
                );
                end_tail(&done, &mut tail);
                say("");
                if !active.is_empty() {
                    // Without a session nothing came from the guest, so nothing can be lost.
                    let clean = session.is_none_or(sync::Session::end);
                    if clean {
                        let _ = fs::remove_file(m.maps_disk());
                    } else {
                        keep_unsynced(m, &stamp);
                    }
                }
                step(&format!(
                    "{} has stopped (ran {}).",
                    m.short_name(),
                    ran(started.elapsed())
                ));
                let held = maps::held(m).len();
                if held > 0 {
                    let (n, s) = if held == 1 {
                        ("One guest change", "is")
                    } else {
                        (&*format!("{held} guest changes"), "are")
                    };
                    say(&format!(
                        "\x1b[33m{n} to protected paths {s} held: lazaret held {}\x1b[0m",
                        m.cli_arg()
                    ));
                }
                Ok(ExitCode::SUCCESS)
            }
            Ready::Exited => Err(format!(
                "the VM exited during boot. Hypervisor output ({}):\n{}",
                m.vmm_log().display(),
                crate::text::escape_log(&fs::read(m.vmm_log()).unwrap_or_default())
            )),
            Ready::Interrupted => {
                let _ = child.kill();
                let _ = child.wait();
                Err("interrupted during boot".into())
            }
            Ready::Timeout => {
                let _ = child.kill();
                let _ = child.wait();
                Err(format!(
                    "the guest did not report ready within {}s; see {} and {}",
                    READY_TIMEOUT.as_secs(),
                    m.serial_log().display(),
                    m.vmm_log().display()
                ))
            }
        };
        end_tail(&done, &mut tail);
        firewall.end_run();
        if let Some(line) = bindings.summary() {
            say(&line);
        }
        result
    })();
    maps::forget_adhoc(m, &adhoc);
    let _ = fs::remove_file(m.swap_disk());
    if result.is_err() {
        // Nothing was synced yet: the host has everything.
        let _ = fs::remove_file(m.maps_disk());
    }
    clear_dir(&rt);
    let _ = fs::remove_dir(&rt);
    result
}

/// The hypervisor with what every boot of `m` has: kernel, init, CPUs, memory, serial log.
pub fn hypervisor(
    m: &Machine,
    runtime: &Runtime,
    cmdline: &str,
    cpus: u32,
    memory: Size,
    nested: bool,
) -> Result<Command, String> {
    #[cfg(target_os = "linux")]
    host::kvm_features().map_err(|e| format!("{e}. See 'lazaret check'."))?;
    let vmm_log =
        File::create(m.vmm_log()).map_err(|e| format!("{}: {e}", m.vmm_log().display()))?;
    let mut cmd = Command::new(&runtime.hypervisor);
    crate::secrets::scrub(&mut cmd);
    cmd.arg("--kernel")
        .arg(&runtime.kernel)
        .arg("--initramfs")
        .arg(&runtime.initramfs)
        .args(["--cmdline", cmdline])
        .args([
            "--cpus",
            &format!("boot={cpus},nested={}", if nested { "on" } else { "off" }),
        ])
        .args(["--memory", &format!("size={}M", memory.0 >> 20)])
        .arg("--serial")
        .arg(format!("file={}", m.serial_log().display()))
        .args(["--console", "off"])
        .stdin(Stdio::null())
        .stdout(vmm_log.try_clone().map_err(|e| e.to_string())?)
        .stderr(vmm_log)
        // Its own process group: Ctrl-C reaches only us, and we shut the guest down.
        .process_group(0);
    Ok(cmd)
}

/// Starts the hypervisor. It inherits the lock, so the machine counts as running as long as
/// the VM does, even if this process is killed.
pub fn spawn(mut cmd: Command, lock: &Lock) -> Result<Child, String> {
    fcntl_setfd(lock.0.as_fd(), FdFlags::empty()).map_err(|e| format!("lock: {e}"))?;
    let spawned = cmd.spawn();
    let _ = fcntl_setfd(lock.0.as_fd(), FdFlags::CLOEXEC);
    spawned.map_err(|e| format!("start {}: {e}", cmd.get_program().display()))
}

/// The gateway and sync hold several descriptors per guest connection; the usual soft limit
/// of 1024 is low for that.
fn raise_open_files() {
    use rustix::process::{Resource, getrlimit, setrlimit};
    let mut lim = getrlimit(Resource::Nofile);
    if lim.current < lim.maximum {
        lim.current = lim.maximum;
        let _ = setrlimit(Resource::Nofile, lim);
    }
}

/// The guest's copy of the maps may hold changes the host never got: keep it aside.
fn keep_unsynced(m: &Machine, stamp: &str) {
    let to = m.dir.join(format!("maps-unsynced-{stamp}.ext4"));
    if fs::rename(m.maps_disk(), &to).is_ok() {
        say(&format!(
            "\x1b[33mThe last changes in the guest's synced folders may not have reached the host.\n\
             Their disk is kept as {} (no recovery tool yet; delete it if you don't need it).\x1b[0m",
            paths::tilde(&to)
        ));
    }
}

fn show_maps(active: &[Active]) {
    use crate::machine::row;
    if active.is_empty() {
        return say(&row("Folders", "none"));
    }
    for (i, a) in active.iter().enumerate() {
        let line = format!(
            "{:?}: {} <-> {}",
            a.name,
            paths::tilde(&a.host),
            maps::guest_display(&a.guest)
        );
        say(&row(if i == 0 { "Folders" } else { "" }, &line));
        for l in protected_lines(&a.protect.patterns(), 80) {
            say(&l);
        }
    }
}

/// "protected: a, b, c" under a folder, wrapped at `width` under the first path.
fn protected_lines(patterns: &[String], width: usize) -> Vec<String> {
    const HEAD: &str = "              protected: ";
    if patterns.is_empty() {
        return vec![format!("{HEAD}nothing")];
    }
    let mut lines = vec![HEAD.to_string()];
    for (i, p) in patterns.iter().enumerate() {
        let item = if i + 1 < patterns.len() {
            format!("{p},")
        } else {
            p.clone()
        };
        let line = lines.last_mut().unwrap();
        if line.len() > HEAD.len() && line.len() + 1 + item.len() > width {
            lines.push(format!("{:width$}{item}", "", width = HEAD.len()));
        } else {
            if line.len() > HEAD.len() {
                line.push(' ');
            }
            line.push_str(&item);
        }
    }
    lines
}

/// A --disk value. The guest finds its disks by serial, "lazaret-" and `name`: the host
/// sets serials, while the guest could change labels.
pub fn disk_arg(path: &Path, name: &str, extra: &str) -> String {
    format!(
        "path={}{extra},serial=lazaret-{name},image_type=raw",
        path.display()
    )
}

/// A message for each SIGINT, SIGTERM or SIGHUP.
pub fn stop_signals() -> Result<Receiver<()>, String> {
    let mut signals =
        Signals::new([SIGINT, SIGTERM, SIGHUP]).map_err(|e| format!("signal handling: {e}"))?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for _ in signals.forever() {
            if tx.send(()).is_err() {
                return;
            }
        }
    });
    Ok(rx)
}

enum Ready {
    Yes,
    Exited,
    Interrupted,
    Timeout,
}

fn wait_ready(child: &mut Child, serial: &Path, stop: &Receiver<()>) -> Ready {
    let start = Instant::now();
    while start.elapsed() < READY_TIMEOUT {
        if fs::read_to_string(serial).is_ok_and(|log| log.contains(READY_LINE)) {
            return Ready::Yes;
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            return Ready::Exited;
        }
        if stop.try_recv().is_ok() {
            return Ready::Interrupted;
        }
        thread::sleep(POLL);
    }
    Ready::Timeout
}

fn run_until_stopped(
    child: &mut Child,
    socket: &Path,
    stop: &Receiver<()>,
    session: Option<&sync::Session>,
    name: &str,
    tick: &mut dyn FnMut(),
) {
    let mut stopping: Option<Instant> = None;
    let mut killed = false;
    loop {
        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
            return;
        }
        if stop.try_recv().is_ok() {
            if stopping.is_none() {
                say("");
                step(&format!("Stopping {name} (press Ctrl-C again to kill it)"));
                let socket = socket.to_path_buf();
                thread::spawn(move || {
                    if let Err(e) = control::shutdown(&socket) {
                        say(&format!("    {e}"));
                    }
                });
                stopping = Some(Instant::now());
            } else if !killed {
                say("    killing the VM");
                let _ = child.kill();
                killed = true;
            }
        }
        if stopping.is_none() {
            tick();
        }
        // The guest syncs its last changes before powering off: wait while data moves.
        let since = stopping.map(|t| match session {
            Some(s) => t.max(s.last_activity()),
            None => t,
        });
        if let Some(since) = since
            && since.elapsed() > STOP_TIMEOUT
            && !killed
        {
            say(&format!(
                "    the guest did not power off within {}s; killing the VM",
                STOP_TIMEOUT.as_secs()
            ));
            let _ = child.kill();
            killed = true;
        }
        thread::sleep(POLL);
    }
}

/// What this run will do, known before the VM starts.
fn show_plan(m: &Machine, rows: Vec<String>, active: &[Active], can_ask: bool) {
    for line in crate::machine::settings(m, rows, can_ask) {
        say(&line);
    }
    show_maps(active);
}

/// Sets the guest's clock now, and again whenever this computer slept or its clock jumped:
/// then the wall clock moves on further than Instant, which stops during sleep.
fn keep_time(socket: PathBuf) {
    const CHECK: Duration = Duration::from_secs(2);
    let _ = control::time(&socket);
    thread::spawn(move || {
        let (mut wall, mut since) = (SystemTime::now(), Instant::now());
        loop {
            thread::sleep(CHECK);
            let (now, mono) = (SystemTime::now(), Instant::now());
            let jumped = now
                .duration_since(wall)
                .map_or(true, |d| d.abs_diff(mono - since) > Duration::from_secs(1));
            if jumped {
                let _ = control::time(&socket);
            }
            (wall, since) = (now, mono);
        }
    });
}

/// Starts the guest's ~/.config/lazaret/boot, if it has one, now that folders and
/// credentials are in place.
fn boot_script(m: &Machine, socket: &Path) {
    match control::boot(socket) {
        Ok(false) => {}
        Ok(true) => say(&format!(
            "\nBoot script: ~/.config/lazaret/boot runs in tmux session 'boot' \
             (lazaret attach {} boot)",
            m.cli_arg()
        )),
        Err(e) => say(&format!("\x1b[33mboot script: {e}\x1b[0m")),
    }
}

/// Shown once attach and shell work.
fn banner(m: &Machine) {
    let arg = m.cli_arg();
    let (attach, shell, stop) = (
        format!("lazaret attach {arg}"),
        format!("lazaret shell {arg}"),
        format!("lazaret stop {arg}"),
    );
    let session = crate::DEFAULT_SESSION;
    let w = attach.len().max(shell.len()).max(stop.len()) + 3;
    say(&format!(
        "\n\x1b[1;32m==> {} is running.\x1b[0m In another terminal:\n\
         \x20 {attach:<w$}terminal in tmux session '{session}'\n\
         \x20 {shell:<w$}plain shell\n\
         \x20 {stop:<w$}power off (or Ctrl-C here)\n",
        m.short_name()
    ));
}

fn end_tail(done: &AtomicBool, tail: &mut Option<JoinHandle<()>>) {
    done.store(true, Ordering::SeqCst);
    if let Some(t) = tail.take() {
        let _ = t.join();
    }
}

/// Kernel command line. Skips the KVM drivers the guest can't use, which only complain:
/// both without nested KVM, the other vendor's with it.
pub fn cmdline(nested: bool) -> String {
    if cfg!(target_os = "macos") {
        // Apple's framework: a virtio console, and no x86 KVM drivers.
        return "console=hvc0 quiet".into();
    }
    let cpu = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let has = |flag: &str| {
        cpu.lines()
            .find(|l| l.starts_with("flags"))
            .is_some_and(|l| l.split_whitespace().any(|f| f == flag))
    };
    let skip = match (nested, has("vmx"), has("svm")) {
        (false, _, _) => "vt_init,svm_init",
        (true, true, false) => "svm_init",
        (true, false, true) => "vt_init",
        _ => "",
    };
    let mut c = "console=ttyS0 quiet".to_string();
    if !skip.is_empty() {
        c.push_str(&format!(" initcall_blacklist={skip}"));
    }
    c
}

/// Prints the guest's serial log as it grows, escaped, until `done` and fully read.
/// A guest that never writes a newline must not make us buffer without limit.
const MAX_LOG_LINE: usize = 64 << 10;

/// `read` counts the bytes taken in; every whole line among them has been printed.
fn tail_log(path: &Path, done: &AtomicBool, read: &AtomicU64) {
    let mut file = None;
    let mut pending = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if file.is_none() {
            file = File::open(path).ok();
        }
        let n = file.as_mut().map_or(0, |f| f.read(&mut buf).unwrap_or(0));
        if n > 0 {
            pending.extend_from_slice(&buf[..n]);
            if let Some(end) = pending.iter().rposition(|&b| b == b'\n') {
                let lines: Vec<u8> = pending.drain(..=end).collect();
                let shown: Vec<u8> = lines
                    .split_inclusive(|&b| b == b'\n')
                    .filter(|l| !power_down(l))
                    .flatten()
                    .copied()
                    .collect();
                print_raw(&crate::text::escape_log(&shown));
            } else if pending.len() > MAX_LOG_LINE {
                print_raw(&crate::text::escape_log(&pending));
                pending.clear();
            }
            read.fetch_add(n as u64, Ordering::SeqCst);
            continue;
        }
        if done.load(Ordering::SeqCst) {
            if !pending.is_empty() {
                print_raw(&crate::text::escape_log(&pending));
                say("");
            }
            return;
        }
        thread::sleep(POLL);
    }
}

/// The kernel's last line, "[   65.241649] reboot: Power down": the stop line says it.
fn power_down(line: &[u8]) -> bool {
    line.starts_with(b"[") && line.trim_ascii_end().ends_with(b"] reboot: Power down")
}

/// "12s", "1m 05s", "2h 03m".
fn ran(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
    }
}

fn clear_dir(dir: &PathBuf) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let _ = fs::remove_file(e.path());
        }
    }
}

pub fn step(msg: &str) {
    say(&format!("\x1b[1m==> {msg}\x1b[0m"));
}

/// Writes a line, ignoring errors: a closed terminal must not stop the shutdown.
pub fn say(msg: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{msg}");
    let _ = out.flush();
}

fn print_raw(text: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_line_parts() {
        assert!(power_down(b"[   65.241649] reboot: Power down\n"));
        assert!(!power_down(b"reboot: Power down\n"));
        assert_eq!(ran(Duration::from_secs(12)), "12s");
        assert_eq!(ran(Duration::from_secs(65)), "1m 05s");
        assert_eq!(ran(Duration::from_secs(7380)), "2h 03m");
    }

    #[test]
    fn protected_lists() {
        assert_eq!(
            protected_lines(&[], 80),
            ["              protected: nothing"]
        );
        let two = [".git/config".to_string(), ".claude".to_string()];
        assert_eq!(
            protected_lines(&two, 80),
            ["              protected: .git/config, .claude"]
        );
        let default = crate::config::default_protect();
        let lines = protected_lines(&default, 80);
        assert!(lines.len() > 1 && lines.iter().all(|l| l.len() <= 80));
        assert!(lines[1..].iter().all(|l| l.starts_with(&" ".repeat(25))));
        let joined: Vec<String> = lines
            .iter()
            .flat_map(|l| {
                l[25..]
                    .split(", ")
                    .map(|w| w.trim_end_matches(',').to_string())
            })
            .collect();
        assert_eq!(joined, default);
    }
}
