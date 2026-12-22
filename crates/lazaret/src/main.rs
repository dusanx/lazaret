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
mod base;
mod cache;
mod check;
mod config;
mod control;
mod disk;
mod downloads;
mod filter;
mod forward;
mod host;
mod hybrid_vsock;
mod initramfs;
mod machine;
mod maps;
mod paths;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod question;
mod resize;
mod secrets;
mod start;
mod sync;
mod text;
// The only module with unsafe code outside small ioctl helpers: Apple's framework API.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod vz;

// Only for build.rs, which embeds init (see there).
use lazaret_init as _;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use lazaret_proto::valid_session_name;

use config::{PortMap, Size};
use machine::{InitOptions, Machine};

const DEFAULT_SESSION: &str = "main";
const MACHINE_HELP: &str = "A name, or a directory path (./dir, /dir, ~/dir)";

/// The main help, with the commands in groups (clap has no groups for them). A test checks
/// that it lists every command with its own description.
const HELP_TEMPLATE: &str = "\
{about-with-newline}
{usage-heading} {usage}

Running a machine:
  start   Run a machine in this terminal; Ctrl-C powers it off
  attach  Terminal in a tmux session of a running machine (detach with Ctrl-b d)
  shell   Plain shell in a running machine, like ssh
  stop    Power a running machine off

Machines:
  init    Create a machine
  list    List machines
  status  Settings, disks and state of a machine
  edit    Open machine.toml in $VISUAL or $EDITOR, then check it
  clone   Copy a stopped machine: settings, firewall and disks (not held changes)
  reset   Discard a machine's system changes (installed packages); /home is kept
  resize  Grow or shrink a stopped machine's system or home disk; without a size, list them

Held changes from synced folders:
  held    List guest changes to protected paths, held for review
  accept  Write held changes into the host folder
  drop    Throw held changes away

This computer:
  check   Check that this computer can run machines and build the base image
  setup   Get what machines need: the pinned hypervisor and kernel, and the base image

  help    Print this message or the help of the given subcommand(s)

Options:
{options}{after-help}";

#[derive(Parser)]
#[command(
    name = "lazaret",
    version,
    about = "Run programs in a small VM; network, credentials and files cross only under control.",
    help_template = HELP_TEMPLATE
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
        /// Memory in GB, like 2 or 1.5 [default: 2, at most a quarter of the host's]
        #[arg(long, value_name = "GB")]
        memory_gb: Option<Size>,
        /// System disk in GB: changes over the base [default: 32, sparse]
        #[arg(long, value_name = "GB")]
        system_gb: Option<Size>,
        /// Home disk in GB: /home/user [default: 32, sparse]
        #[arg(long, value_name = "GB")]
        home_gb: Option<Size>,
        /// Swap in GB, 0 for none [default: same as memory, sparse]
        #[arg(long, value_name = "GB")]
        swap_gb: Option<Size>,
    },
    /// Run a machine in this terminal; Ctrl-C powers it off
    Start {
        #[arg(help = MACHINE_HELP)]
        machine: String,
        /// Sync a map from machine.toml, or a folder as HOST:GUEST (repeatable; only these)
        /// [default: maps with start = true]
        #[arg(long = "map", value_name = "NAME|HOST:GUEST")]
        maps: Vec<String>,
        /// Sync no folders
        #[arg(long, conflicts_with = "maps")]
        no_maps: bool,
        /// CPUs for this start, instead of machine.toml's
        #[arg(long)]
        cpus: Option<u32>,
        /// Memory in GB for this start, instead of machine.toml's
        #[arg(long, value_name = "GB")]
        memory_gb: Option<Size>,
        /// A guest port for this start, "8765" or "9000:80" (repeatable; replaces machine.toml's)
        #[arg(long = "port", value_name = "PORT")]
        ports: Vec<PortMap>,
        /// No ports for this start
        #[arg(long, conflicts_with = "ports")]
        no_ports: bool,
        /// Nested VMs on for this start
        #[arg(long, conflicts_with = "no_nested")]
        nested: bool,
        /// Nested VMs off for this start
        #[arg(long)]
        no_nested: bool,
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
        #[arg(help = MACHINE_HELP, required_unless_present = "secrets")]
        machine: Option<String>,
        /// Open firewall.toml instead: which domains the guest may reach
        #[arg(long)]
        firewall: bool,
        /// Open ~/.config/lazaret/secrets.toml instead: commands that print secrets
        #[arg(long, conflicts_with_all = ["machine", "firewall"])]
        secrets: bool,
    },
    /// List machines
    List,
    /// Copy a stopped machine: settings, firewall and disks (not held changes)
    Clone {
        /// The machine to copy: a name, or a path
        source: String,
        /// The new machine: a name, or a path
        target: String,
    },
    /// Get what machines need: the pinned hypervisor and kernel, and the base image
    Setup {
        /// Build the base image here even if there is one (to verify it, or to make your own)
        #[arg(long)]
        build: bool,
        /// For releases: also write the base, gzipped, into DIR and print its downloads.txt line
        #[arg(long, hide = true, value_name = "DIR")]
        pack: Option<std::path::PathBuf>,
    },
    /// Check that this computer can run machines and build the base image
    Check {
        /// Print only problems, and one line when all is well
        #[arg(long)]
        quiet: bool,
    },
    /// Discard a machine's system changes (installed packages); /home is kept
    Reset {
        #[arg(help = MACHINE_HELP)]
        machine: String,
    },
    /// Grow or shrink a stopped machine's system or home disk; without a size, list them
    Resize {
        #[arg(help = MACHINE_HELP)]
        machine: String,
        #[arg(value_parser = ["system", "home"], requires = "gb")]
        disk: Option<String>,
        /// The new size in GB, like 64 or 0.5
        #[arg(requires = "disk")]
        gb: Option<Size>,
    },
}

/// Whether this program was started under another name: the helpers on macOS.
#[cfg(target_os = "macos")]
fn started_as(name: &str) -> bool {
    std::env::args_os()
        .next()
        .is_some_and(|a| std::path::Path::new(&a).file_name() == Some(name.as_ref()))
}

fn main() -> ExitCode {
    #[cfg(target_os = "macos")]
    if started_as(vz::NAME) {
        return vz::main();
    }
    #[cfg(target_os = "macos")]
    if started_as(question::NAME) {
        return question::main();
    }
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
        Cmd::Setup { build, pack } => downloads::runtime()
            .and_then(|()| if build { base::build() } else { base::ensure() })
            .and_then(|()| pack.map_or(Ok(()), |dir| base::pack(&dir)))
            .map(ok),
        Cmd::Check { quiet } => Ok(if check::run(quiet) {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }),
        Cmd::Init {
            machine,
            cpus,
            memory_gb,
            system_gb,
            home_gb,
            swap_gb,
        } => {
            let opts = InitOptions {
                cpus,
                memory: memory_gb,
                system: system_gb,
                home: home_gb,
                swap: swap_gb,
            };
            machine::init(&Machine::resolve(&machine)?, opts).map(ok)
        }
        Cmd::Start {
            machine,
            maps,
            no_maps,
            cpus,
            memory_gb,
            ports,
            no_ports,
            nested,
            no_nested,
        } => {
            let choice = start::MapChoice {
                names: maps,
                none: no_maps,
            };
            let over = start::Overrides {
                cpus,
                memory: memory_gb,
                ports: (no_ports || !ports.is_empty()).then_some(ports),
                nested: (nested || no_nested).then_some(nested),
            };
            start::run(&Machine::resolve(&machine)?, choice, over)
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
            wait_for_copies(&m)?;
            attach::run(&socket, Some(session), config.clipboard)
        }
        Cmd::Shell { machine } => {
            let m = Machine::resolve(&machine)?;
            let socket = m.running_socket()?;
            let config = m.load()?;
            wait_for_copies(&m)?;
            attach::run(&socket, None, config.clipboard)
        }
        Cmd::Stop { machine } => stop(&Machine::resolve(&machine)?).map(ok),
        Cmd::Status { machine } => machine::status(&Machine::resolve(&machine)?).map(ok),
        Cmd::Edit {
            machine,
            firewall,
            secrets,
        } => match machine {
            Some(machine) if !secrets => edit(&Machine::resolve(&machine)?, firewall).map(ok),
            _ => edit_secrets().map(ok),
        },
        Cmd::List => machine::list().map(ok),
        Cmd::Reset { machine } => machine::reset(&Machine::resolve(&machine)?).map(ok),
        Cmd::Clone { source, target } => {
            machine::clone(&Machine::resolve(&source)?, &Machine::resolve(&target)?).map(ok)
        }
        Cmd::Resize { machine, disk, gb } => {
            let m = Machine::resolve(&machine)?;
            match (disk, gb) {
                (Some(disk), Some(gb)) => resize::resize(&m, &disk, gb),
                _ => resize::list(&m),
            }
            .map(ok)
        }
    }
}

/// Waits until the first copy of every synced folder is in place in the guest, so nothing
/// runs there on an empty folder (or writes into it, which would stop the map).
fn wait_for_copies(m: &Machine) -> Result<(), String> {
    let rt = m.runtime_dir()?;
    // Written by start: each map's host folder, ad-hoc ones included.
    let folders = std::fs::read_to_string(rt.join("maps")).unwrap_or_default();
    let host = |name: &str| {
        folders
            .lines()
            .find_map(|l| l.split_once('\t').filter(|(n, _)| *n == name))
            .map(|(_, h)| h.to_string())
    };
    let mut told = false;
    loop {
        let copying: Vec<String> = sync::states(&rt)
            .into_iter()
            .filter(|(name, state)| {
                // A copy whose 'lazaret start' is gone never finishes.
                sync::copying(state) && host(name).is_some_and(|h| maps::syncing(&h))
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
    let socket = m.running_socket()?;
    let pid = m.vm_pid();
    control::shutdown(&socket)?;
    let since = Instant::now();
    // A new start of the machine writes another pid: the one asked to stop is gone.
    while m.running() && m.vm_pid() == pid {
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
fn open_editor(path: &std::path::Path) -> Result<(), String> {
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|e| !e.trim().is_empty())
        .unwrap_or_else(|| "vi".into());
    // Through sh, like git: EDITOR may carry arguments ("emacsclient -t").
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", &format!("{editor} \"$1\""), "sh"])
        .arg(path)
        .status()
        .map_err(|e| format!("sh: {e}"))?;
    if !status.success() {
        return Err(format!(
            "the editor ({editor}) failed; set VISUAL or EDITOR to the one you use"
        ));
    }
    Ok(())
}

fn edit_secrets() -> Result<(), String> {
    let path = secrets::ensure()?;
    open_editor(&path)?;
    let shown = paths::tilde(&path);
    secrets::check_private(&path)?;
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{shown}: {e}"))?;
    secrets::parse(&text).map_err(|e| format!("{shown}: {e}"))?;
    out!("secrets.toml is fine; its commands run when a machine that uses them starts.");
    Ok(())
}

fn edit(m: &Machine, firewall: bool) -> Result<(), String> {
    m.require()?;
    let path = if firewall {
        m.ensure_firewall()?;
        m.firewall_path()
    } else {
        m.config_path()
    };
    open_editor(&path)?;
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
    let config = m.load().ok();
    for h in &all {
        let adhoc = config
            .as_ref()
            .is_none_or(|c| !c.maps.contains_key(&h.map))
            .then(|| maps::adhoc_host(m, &h.map))
            .flatten()
            .map(|p| format!("  [--map {}]", paths::tilde(&p)))
            .unwrap_or_default();
        out!("  {}{adhoc}", maps::describe(h));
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
                match maps::adhoc_host(m, &h.map) {
                    Some(host) if host.is_dir() => maps::accept(m, h, &host),
                    Some(host) => Err(format!("{} is not a folder any more", host.display())),
                    None => Err(format!("map {} is no longer in machine.toml", h.map)),
                }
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
    fn help_lists_every_command() {
        for c in Cli::command().get_subcommands() {
            let about = c.get_about().map(|a| a.to_string()).unwrap_or_default();
            let line = format!("\n  {:<8}{about}\n", c.get_name());
            assert_eq!(HELP_TEMPLATE.matches(&line).count(), 1, "{}", c.get_name());
        }
    }

    #[test]
    fn cli_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses() {
        let parse = |args: &[&str]| Cli::try_parse_from([&["lazaret"], args].concat());
        assert!(parse(&["attach", "work"]).is_ok());
        assert!(parse(&["attach", "./vm", "dev"]).is_ok());
        assert!(parse(&["init", "w", "--memory-gb", "4", "--cpus", "2"]).is_ok());
        assert!(parse(&["init", "w", "--memory-gb", "1.5", "--swap-gb", "0"]).is_ok());
        assert!(parse(&["init", "w", "--memory-gb", "4G"]).is_err());
        assert!(parse(&["init", "w", "--memory", "4"]).is_err());
        assert!(parse(&["start", "w", "--cpus", "8", "--memory-gb", "12"]).is_ok());
        assert!(parse(&["start", "w", "--port", "3000", "--port", "9000:80"]).is_ok());
        assert!(parse(&["start", "w", "--port", "3000", "--no-ports"]).is_err());
        assert!(parse(&["start", "w", "--port", "http"]).is_err());
        assert!(parse(&["start", "w", "--nested"]).is_ok());
        assert!(parse(&["start", "w", "--nested", "--no-nested"]).is_err());
        assert!(parse(&["start", "w", "--map", "~/x:~/x", "--map", "p"]).is_ok());
        assert!(parse(&["start"]).is_err());
        assert!(parse(&["start", "w", "--map", "a", "--map", "b"]).is_ok());
        assert!(parse(&["start", "w", "--map", "a", "--no-maps"]).is_err());
        assert!(parse(&["accept", "w", "p:.git/hooks"]).is_ok());
        assert!(parse(&["edit", "w"]).is_ok());
        assert!(parse(&["edit", "w", "--firewall"]).is_ok());
        assert!(parse(&["edit"]).is_err());
        assert!(parse(&["edit", "--secrets"]).is_ok());
        assert!(parse(&["edit", "w", "--secrets"]).is_err());
        assert!(parse(&["edit", "--firewall", "--secrets"]).is_err());
    }
}
