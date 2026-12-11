//! PID 1 inside the Lazaret guest: mounts the disks, switches to the overlay root, then
//! serves terminal sessions and control messages over vsock until told to power off.

mod children;
mod control;
mod disks;
mod mounts;
mod power;
mod shell;
mod terminal;
mod user;
mod vsock;

use std::fmt::Display;
use std::thread;

use lazaret_proto::{CONTROL_PORT, TERMINAL_PORT};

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

fn run() -> Res<()> {
    mounts::early()?;
    rustix::system::sethostname(HOSTNAME.as_bytes()).ctx("set hostname")?;

    let base = disks::find_by_label("lazaret-base")?;
    let scratch = disks::find_by_label("lazaret-scratch")?;
    let home = disks::find_by_label("lazaret-home")?;
    mounts::root(&base, &scratch, &home)?;
    mounts::switch_root()?;
    if let Err(e) = user::ensure_home() {
        println!("lazaret-init: {e}");
    }

    let control = vsock::listen_on(CONTROL_PORT)?;
    let terminal = vsock::listen_on(TERMINAL_PORT)?;
    thread::spawn(move || control::serve(control));
    thread::spawn(move || terminal::serve(terminal));
    println!("lazaret-init: ready (control port {CONTROL_PORT}, terminal port {TERMINAL_PORT})");

    children::reap_forever()
}
