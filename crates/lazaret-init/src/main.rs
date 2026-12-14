//! PID 1 inside the Lazaret guest: mounts the disks, switches to the overlay root, then
//! serves terminal sessions and control messages over vsock until told to power off.

mod changes;
mod children;
mod control;
mod disks;
mod maps;
mod mounts;
mod net;
mod power;
mod setup;
mod shell;
mod terminal;
mod user;
mod vsock;

use std::fmt::Display;
use std::thread;

use lazaret_proto::{CONTROL_PORT, FORWARD_PORT, SYNC_PORT, TERMINAL_PORT};

const HOSTNAME: &str = "lazaret";

pub type Res<T> = Result<T, String>;

/// Adds a short description of what failed to an error.
pub trait Context<T> {
    fn ctx(self, what: &str) -> Res<T>;
}

impl<T, E: Display> Context<T> for Result<T, E> {
    fn ctx(self, what: &str) -> Res<T> {
        self.map_err(|e| format!("{what}: {e}"))
    }
}

fn main() {
    if std::process::id() != 1 {
        eprintln!("lazaret-init: must run as PID 1");
        std::process::exit(1);
    }
    std::panic::set_hook(Box::new(|info| {
        eprintln!("lazaret-init: panic: {info}");
        power::power_off();
    }));

    if let Err(e) = run() {
        eprintln!("lazaret-init: error: {e}");
    }
    power::power_off();
}

/// Turns on the swap disk, if the host attached one. Freed pages are discarded, so the
/// host's sparse file shrinks again.
fn swap_on() {
    let Some(dev) = disks::find_swap("lazaret-swap") else {
        return;
    };
    let mut cmd = std::process::Command::new("/usr/sbin/swapon");
    cmd.arg("--discard").arg(&dev).env_clear();
    match children::output(&mut cmd, "swapon", 0) {
        Ok((0, _)) => println!("lazaret-init: swap on {}", dev.display()),
        Ok((status, _)) => println!("lazaret-init: swapon failed with status {status}"),
        Err(e) => println!("lazaret-init: {e}"),
    }
}

fn run() -> Res<()> {
    mounts::early()?;
    rustix::system::sethostname(HOSTNAME.as_bytes()).ctx("set hostname")?;

    let base = disks::find_by_label("lazaret-base")?;
    let system = disks::find_by_label("lazaret-system")?;
    let home = disks::find_by_label("lazaret-home")?;
    mounts::root(&base, &system, &home)?;
    changes::summarize(
        std::path::Path::new(mounts::LOWER),
        std::path::Path::new(mounts::SYSTEM_UPPER),
    );
    mounts::switch_root()?;
    if let Err(e) = user::ensure_home() {
        println!("lazaret-init: {e}");
    }
    user::share_kvm();
    // Its own thread: waiting for swapon needs the reaper, which runs at the end of run().
    thread::spawn(swap_on);

    net::loopback_up()?;
    let proxy = net::listen_proxy()?;
    thread::spawn(move || net::serve_proxy(proxy));
    net::mark_guest();

    maps::remove_made_folders();
    let maps_disk = maps::mount_disk();
    let sync = vsock::listen_on(SYNC_PORT)?;
    thread::spawn(move || maps::serve(sync, maps_disk));
    let forward = vsock::listen_on(FORWARD_PORT)?;
    thread::spawn(move || net::serve_forward(forward));
    let control = vsock::listen_on(CONTROL_PORT)?;
    let terminal = vsock::listen_on(TERMINAL_PORT)?;
    thread::spawn(move || control::serve(control));
    thread::spawn(move || terminal::serve(terminal));
    println!("lazaret-init: ready (control port {CONTROL_PORT}, terminal port {TERMINAL_PORT})");

    children::reap_forever()
}
