//! The `lazaret` command.

/// println that ignores a closed stdout, as in `lazaret status | head -2`.
macro_rules! out {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($t)*);
    }};
}

mod ask;
mod attach;
mod cache;
mod config;
mod control;
mod disk;
mod filter;
mod forward;
mod host;
mod hybrid_vsock;
mod machine;
mod maps;
mod paths;
mod start;
mod sync;
mod text;

use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use lazaret_proto::valid_session_name;

use config::Size;
use machine::{InitOptions, Machine};

const DEFAULT_SESSION: &str = "main";
const MACHINE_HELP: &str = "A name, or a directory path (./dir, /dir, ~/dir)";

#[derive(Parser)]
#[command(
    name = "lazaret",
    version,
    about = "Run programs in a small VM; network, credentials and files cross only under control.\n\
             Experimental."
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a machine
    Init {
        #[arg(help = MACHINE_HELP)]
        machine: String,
        /// Number of CPUs [default: half the host's, 1 to 4]
        #[arg(long)]
        cpus: Option<u32>,
        /// Memory, like 2G [default: 2G, at most a quarter of the host's]
        #[arg(long)]
        memory: Option<Size>,
        /// System disk size: changes over the base [default: 32G, sparse]
        #[arg(long, value_name = "SIZE")]
        system_size: Option<Size>,
        /// Home disk size: /home/user [default: 32G, sparse]
        #[arg(long, value_name = "SIZE")]
        home_size: Option<Size>,
        /// Swap size, 0 for none [default: same as memory, sparse]
        #[arg(long, value_name = "SIZE")]
        swap_size: Option<Size>,
    },
    /// Run a machine in this terminal; Ctrl-C powers it off
    Start {
        #[arg(help = MACHINE_HELP)]
        machine: String,
        /// Sync this map from machine.toml (repeatable) [default: maps with start = true]
        #[arg(long = "map", value_name = "NAME")]
        maps: Vec<String>,
        /// Sync no folders
        #[arg(long, conflicts_with = "maps")]
        no_maps: bool,
    },
    /// Terminal in a tmux session of a running machine (detach with Ctrl-b d)
    Attach {
        #[arg(help = MACHINE_HELP)]
        machine: String,
        /// tmux session, created if missing
        #[arg(default_value = DEFAULT_SESSION)]
        session: String,
    },
    /// Plain shell in a running machine, like ssh
    Shell {
        #[arg(help = MACHINE_HELP)]
        machine: String,
    },
    /// Power a running machine off
    Stop {
        #[arg(help = MACHINE_HELP)]
        machine: String,
    },
    /// Settings, disks and state of a machine
    Status {
        #[arg(help = MACHINE_HELP)]
        machine: String,
    },
    /// List guest changes to protected paths, held for review
    Held {
        #[arg(help = MACHINE_HELP)]
        machine: String,
    },
    /// Write held changes into the host folder
    Accept {
        #[arg(help = MACHINE_HELP)]
        machine: String,
        /// MAP or MAP:PATH (a folder covers what is inside) [default: all]
        items: Vec<String>,
    },
    /// Throw held changes away
    Drop {
        #[arg(help = MACHINE_HELP)]
        machine: String,
        /// MAP or MAP:PATH (a folder covers what is inside) [default: all]
        items: Vec<String>,
    },
    /// Open machine.toml in $VISUAL or $EDITOR, then check it
    Edit {
        #[arg(help = MACHINE_HELP)]
        machine: String,
        /// Open firewall.toml instead: which names the guest may reach
        #[arg(long)]
        firewall: bool,
    },
    /// List machines
    List,
    /// Discard a machine's system changes (installed packages); /home is kept
    Reset {
        #[arg(help = MACHINE_HELP)]
        machine: String,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("lazaret: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cmd: Cmd) -> Result<ExitCode, String> {
    let ok = |()| ExitCode::SUCCESS;
    match cmd {
        Cmd::Init {
            machine,
            cpus,
            memory,
            system_size,
            home_size,
            swap_size,
        } => {
            let opts = InitOptions {
                cpus,
                memory,
                system: system_size,
                home: home_size,
                swap: swap_size,
            };
            machine::init(&Machine::resolve(&machine)?, opts).map(ok)
        }
        Cmd::Start {
            machine,
            maps,
            no_maps,
        } => {
            let choice = start::MapChoice {
                names: maps,
                none: no_maps,
            };
            start::run(&Machine::resolve(&machine)?, choice)
        }
        Cmd::Held { machine } => held(&Machine::resolve(&machine)?).map(ok),
        Cmd::Accept { machine, items } => {
            review(&Machine::resolve(&machine)?, &items, true).map(ok)
        }
        Cmd::Drop { machine, items } => review(&Machine::resolve(&machine)?, &items, false).map(ok),
        Cmd::Attach { machine, session } => {
            if !valid_session_name(&session) {
                return Err(format!(
                    "session names are 1 to {} of A-Z a-z 0-9 _ -",
                    lazaret_proto::MAX_SESSION_NAME
                ));
            }
            let m = Machine::resolve(&machine)?;
            let socket = m.running_socket()?;
            let config = m.load()?;
            wait_for_copies(&m, &config)?;
            attach::run(&socket, Some(session), config.clipboard)
        }
        Cmd::Shell { machine } => {
            let m = Machine::resolve(&machine)?;
            let socket = m.running_socket()?;
            let config = m.load()?;
            wait_for_copies(&m, &config)?;
            attach::run(&socket, None, config.clipboard)
        }
        Cmd::Stop { machine } => stop(&Machine::resolve(&machine)?).map(ok),
        Cmd::Status { machine } => machine::status(&Machine::resolve(&machine)?).map(ok),
        Cmd::Edit { machine, firewall } => edit(&Machine::resolve(&machine)?, firewall).map(ok),
        Cmd::List => machine::list().map(ok),
        Cmd::Reset { machine } => machine::reset(&Machine::resolve(&machine)?).map(ok),
    }
}

/// Waits until the first copy of every synced folder is in place in the guest, so nothing
/// runs there on an empty folder (or writes into it, which would stop the map).
fn wait_for_copies(m: &Machine, config: &config::Config) -> Result<(), String> {
    let rt = m.runtime_dir()?;
    let mut told = false;
    loop {
        let copying: Vec<String> = sync::states(&rt)
            .into_iter()
            .filter(|(name, state)| {
                // A copy whose 'lazaret start' is gone never finishes.
                sync::copying(state)
                    && config
                        .maps
                        .get(name)
                        .is_some_and(|c| maps::syncing(&c.host))
            })
            .map(|(name, _)| name)
            .collect();
        if copying.is_empty() || !m.running() {
            return Ok(());
        }
        if !told {
            eprintln!(
                "Waiting for the first copy of {} into the guest (Ctrl-C gives up)...",
                copying.join(", ")
            );
            told = true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Asks the guest to power off and waits until the VM is gone.
fn stop(m: &Machine) -> Result<(), String> {
    // Long enough for the guest to sync its last changes to folders.
    const WAIT: Duration = Duration::from_secs(60);
    control::shutdown(&m.running_socket()?)?;
    let since = Instant::now();
    while m.running() {
        if since.elapsed() > WAIT {
            return Err(format!(
                "{} did not stop within {}s; Ctrl-C in its start terminal kills it",
                m.display(),
                WAIT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    out!("{} stopped.", m.display());
    Ok(())
}

/// Opens machine.toml in the user's editor, then runs the checks start would.
fn edit(m: &Machine, firewall: bool) -> Result<(), String> {
    m.require()?;
    let path = if firewall {
        m.ensure_firewall()?;
        m.firewall_path()
    } else {
        m.config_path()
    };
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|e| !e.trim().is_empty())
        .unwrap_or_else(|| "vi".into());
    // Through sh, like git: EDITOR may carry arguments ("emacsclient -t").
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("{editor} \"$1\""), "sh"])
        .arg(&path)
        .status()
        .map_err(|e| format!("sh: {e}"))?;
    if !status.success() {
        return Err(format!(
            "the editor ({editor}) failed; set VISUAL or EDITOR to the one you use"
        ));
    }
    if firewall {
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        lazaret_gateway::firewall::parse(&text)
            .map_err(|e| format!("{}: {e}", paths::tilde(&path)))?;
        out!("firewall.toml is fine.");
        if m.running() {
            out!("{} is running; the new rules are in force.", m.display());
        }
        return Ok(());
    }
    let config = m.load()?;
    let names: Vec<String> = config.maps.keys().cloned().collect();
    maps::resolve(m, &config, &names)
        .map_err(|e| format!("{}: {e}", paths::tilde(&m.config_path())))?;
    out!("machine.toml is fine.");
    if m.running() {
        out!(
            "{} is running; changes apply at its next start.",
            m.display()
        );
    }
    Ok(())
}

fn held(m: &Machine) -> Result<(), String> {
    m.require()?;
    let all = maps::held(m);
    if all.is_empty() {
        out!("No held changes.");
        return Ok(());
    }
    out!(
        "Guest changes to protected paths, kept in {}:",
        paths::tilde(&m.held_dir())
    );
    for h in &all {
        out!("  {}", maps::describe(h));
    }
    out!(
        "Look at them there, then: lazaret accept {0} [MAP[:PATH]]... or lazaret drop {0} [MAP[:PATH]]...",
        m.cli_arg()
    );
    Ok(())
}

/// Accepts or drops held changes.
fn review(m: &Machine, items: &[String], accept: bool) -> Result<(), String> {
    m.require()?;
    let config = m.load()?;
    let chosen: Vec<maps::Held> = maps::held(m)
        .into_iter()
        .filter(|h| items.is_empty() || items.iter().any(|i| maps::matches(i, h)))
        .collect();
    if chosen.is_empty() {
        out!("No held changes match.");
        return Ok(());
    }
    let mut failed = false;
    for h in &chosen {
        let result = if accept {
            if !config.maps.contains_key(&h.map) {
                Err(format!("map {} is no longer in machine.toml", h.map))
            } else {
                maps::resolve(m, &config, std::slice::from_ref(&h.map))
                    .and_then(|a| maps::accept(m, h, &a[0].host))
            }
        } else {
            maps::forget(m, h)
        };
        match result {
            Ok(()) => out!(
                "{} {}",
                if accept { "accepted" } else { "dropped " },
                maps::describe(h)
            ),
            Err(e) => {
                failed = true;
                eprintln!("lazaret: {}: {e}", maps::describe(h));
            }
        }
    }
    if failed {
        return Err("some changes were not handled".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses() {
        let parse = |args: &[&str]| Cli::try_parse_from([&["lazaret"], args].concat());
        assert!(parse(&["attach", "work"]).is_ok());
        assert!(parse(&["attach", "./vm", "dev"]).is_ok());
        assert!(parse(&["init", "w", "--memory", "4G", "--cpus", "2"]).is_ok());
        assert!(parse(&["init", "w", "--memory", "4"]).is_err());
        assert!(parse(&["start"]).is_err());
        assert!(parse(&["start", "w", "--map", "a", "--map", "b"]).is_ok());
        assert!(parse(&["start", "w", "--map", "a", "--no-maps"]).is_err());
        assert!(parse(&["accept", "w", "p:.git/hooks"]).is_ok());
        assert!(parse(&["edit", "w"]).is_ok());
        assert!(parse(&["edit", "w", "--firewall"]).is_ok());
        assert!(parse(&["edit"]).is_err());
    }
}
