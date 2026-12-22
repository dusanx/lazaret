//! Firewall questions in the 'lazaret start' terminal, and in a window when there is a
//! desktop (question.py, else zenity). Only the host writes to either, and only keys typed in
//! the start terminal or the window answer, so the guest can neither fake a question nor
//! answer one.

use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use lazaret_gateway::firewall::{ASK_TIMEOUT, Answer, Firewall};
use rustix::termios::{self, LocalModes, OptionalActions, SpecialCodeIndex, Termios};

use crate::start::say;

/// Keys typed sooner than this after a question appears don't answer it.
const KEY_DELAY: Duration = Duration::from_millis(500);
const TICK: Duration = Duration::from_millis(200);

/// Is there someone at this terminal to ask?
pub fn interactive() -> bool {
    termios::isatty(io::stdin().as_fd()) && termios::isatty(io::stdout().as_fd())
}

/// What shows a question as a window.
pub enum Dialog {
    /// Our GTK 4 window (question.py), run by this python3.
    #[cfg(not(target_os = "macos"))]
    Gtk(PathBuf),
    #[cfg(not(target_os = "macos"))]
    Zenity(PathBuf),
    /// Our AppKit window (question.rs): this program, run as lazaret-question.
    #[cfg(target_os = "macos")]
    Mac(PathBuf),
}

#[cfg(not(target_os = "macos"))]
const QUESTION_PY: &str = include_str!("question.py");
/// doc/logo.svg at 160 pixels: GTK reads PNG itself, SVG needs librsvg.
pub const LOGO_PNG: &[u8] = include_bytes!("logo.png");

/// The dialog to use, if there is a desktop: our GTK window if python3 can load GTK 4, else
/// zenity. LAZARET_DIALOG=gtk or zenity picks one, 0 turns the dialog off.
/// On macOS our own window; over SSH only when LAZARET_DIALOG asks for it (not 0).
#[cfg(target_os = "macos")]
pub fn dialog() -> Option<Dialog> {
    let choice = std::env::var("LAZARET_DIALOG").unwrap_or_default();
    if choice == "0" || (choice.is_empty() && std::env::var_os("SSH_CONNECTION").is_some()) {
        return None;
    }
    std::env::current_exe().ok().map(Dialog::Mac)
}

#[cfg(not(target_os = "macos"))]
pub fn dialog() -> Option<Dialog> {
    let set = |v: &str| std::env::var_os(v).is_some_and(|s| !s.is_empty());
    if !(set("WAYLAND_DISPLAY") || set("DISPLAY")) {
        return None;
    }
    let choice = std::env::var("LAZARET_DIALOG").unwrap_or_default();
    let gtk = || {
        let python = find("python3")?;
        let probe = "import gi; gi.require_version('Gtk', '4.0'); from gi.repository import Gtk";
        let mut probe_cmd = Command::new(&python);
        crate::secrets::scrub(&mut probe_cmd);
        let works = probe_cmd
            .args(["-I", "-c", probe])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        works.then_some(Dialog::Gtk(python))
    };
    let zenity = || find("zenity").map(Dialog::Zenity);
    match choice.as_str() {
        "0" => None,
        "gtk" => gtk(),
        "zenity" => zenity(),
        _ => gtk().or_else(zenity),
    }
}

#[cfg(not(target_os = "macos"))]
fn find(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

/// zenity's buttons and the keys they stand for; the safest first, as it may have focus.
fn buttons(hours: u64) -> [(String, u8); 6] {
    [
        ("Deny this run".into(), b'R'),
        (format!("Deny {hours}h"), b'd'),
        ("Deny always".into(), b'D'),
        ("Allow this run".into(), b'r'),
        (format!("Allow {hours}h"), b'a'),
        ("Allow always".into(), b'A'),
    ]
}

/// An open window about one name.
struct Open {
    host: String,
    child: Child,
    hours: u64,
}

impl Open {
    fn new(dialog: &Dialog, machine: &str, host: &str, hours: u64) -> Option<Open> {
        let mut cmd = match dialog {
            #[cfg(not(target_os = "macos"))]
            Dialog::Gtk(python) => {
                let mut cmd = Command::new(python);
                cmd.args(["-I", "-c", QUESTION_PY, machine, host])
                    .arg(hours.to_string())
                    .arg(ASK_TIMEOUT.as_secs().to_string());
                cmd
            }
            #[cfg(not(target_os = "macos"))]
            Dialog::Zenity(zenity) => {
                let mut cmd = Command::new(zenity);
                cmd.args(["--question", "--switch", "--no-markup", "--width=480"])
                    .arg(format!("--title=lazaret {machine}"))
                    .arg(format!(
                        "--text={machine} wants to reach {host}\n\nNo answer within {}s \
                         denies it for 5 minutes.",
                        ASK_TIMEOUT.as_secs()
                    ));
                for (label, _) in buttons(hours) {
                    cmd.arg(format!("--extra-button={label}"));
                }
                cmd
            }
            #[cfg(target_os = "macos")]
            Dialog::Mac(lazaret) => {
                use std::os::unix::process::CommandExt;
                let mut cmd = Command::new(lazaret);
                cmd.arg0(crate::question::NAME)
                    .args([machine, host])
                    .arg(hours.to_string())
                    .arg(ASK_TIMEOUT.as_secs().to_string());
                cmd
            }
        };
        crate::secrets::scrub(&mut cmd);
        #[cfg(not(target_os = "macos"))]
        let gtk = matches!(dialog, Dialog::Gtk(_));
        #[cfg(target_os = "macos")]
        let gtk = false;
        let mut child = cmd
            .stdin(if gtk { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        // Fits in the pipe's buffer, so this never waits; dropping it ends the input.
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(LOGO_PNG);
        }
        Some(Open {
            host: host.to_string(),
            child,
            hours,
        })
    }

    /// None while it is open; then the answer, if one was given.
    fn done(&mut self) -> Option<Option<Answer>> {
        self.child.try_wait().ok()??;
        let mut out = String::new();
        if let Some(mut stdout) = self.child.stdout.take() {
            let _ = stdout.read_to_string(&mut out);
        }
        // Our windows print the key itself, with + for every new name; zenity the label.
        let out = out.trim();
        let (key, all) = match out.as_bytes() {
            [k] => (Some(*k), false),
            [k @ (b'r' | b'R'), b'+'] => (Some(*k), true),
            _ => (
                buttons(self.hours)
                    .into_iter()
                    .find(|(label, _)| label == out)
                    .map(|(_, key)| key),
                false,
            ),
        };
        Some(key.and_then(Answer::from_key).map(|a| Answer { all, ..a }))
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The terminal's settings before single-key mode, put back on drop.
pub struct Keys(Option<Termios>);

/// Single keys, no echo; Ctrl-C still stops the machine.
pub fn single_keys() -> Keys {
    let stdin = io::stdin();
    let Ok(old) = termios::tcgetattr(stdin.as_fd()) else {
        return Keys(None);
    };
    let mut t = old.clone();
    t.local_modes.remove(LocalModes::ICANON | LocalModes::ECHO);
    t.special_codes[SpecialCodeIndex::VMIN] = 1;
    t.special_codes[SpecialCodeIndex::VTIME] = 0;
    let _ = termios::tcsetattr(stdin.as_fd(), OptionalActions::Now, &t);
    Keys(Some(old))
}

impl Drop for Keys {
    fn drop(&mut self) {
        if let Some(old) = &self.0 {
            let _ = termios::tcsetattr(io::stdin().as_fd(), OptionalActions::Now, old);
        }
    }
}

/// Shows each open question, in the terminal and in a dialog (either may be missing), and
/// takes answers from both, until the process ends.
pub fn serve(firewall: Arc<Firewall>, machine: String, terminal: bool, dialog: Option<Dialog>) {
    let (tx, keys) = mpsc::channel();
    if terminal {
        thread::spawn(move || {
            let mut buf = [0u8; 64];
            while let Ok(n @ 1..) = io::stdin().read(&mut buf) {
                if buf[..n].iter().any(|&k| tx.send(k).is_err()) {
                    return;
                }
            }
        });
    }
    let mut shown: Option<(String, Instant)> = None;
    let mut window: Option<Open> = None;
    let mut count = 0;
    loop {
        let open = firewall.questions();
        if terminal && open.len() != count {
            title(&machine, count, open.len());
        }
        count = open.len();
        if open.first() != shown.as_ref().map(|s| &s.0) {
            shown = open.first().map(|host| {
                if terminal {
                    ask(&machine, host, open.len(), firewall.hours());
                }
                (host.clone(), Instant::now())
            });
            // A question settled elsewhere closes its dialog; the next one gets its own.
            window = None;
            if let (Some((host, _)), Some(dialog)) = (&shown, &dialog) {
                window = Open::new(dialog, &machine, host, firewall.hours());
            }
        }
        if let Some(d) = &mut window
            && let Some(answer) = d.done()
        {
            if let Some(answer) = answer {
                say(&format!("gateway: {}", firewall.answer(&d.host, answer)));
            }
            // Closed without an answer: the terminal still asks, until the time runs out.
            window = None;
        }
        match keys.recv_timeout(TICK) {
            Ok(key) => {
                if let Some((host, at)) = &shown
                    && at.elapsed() >= KEY_DELAY
                    && let Some(answer) = Answer::from_key(key)
                {
                    say(&format!("gateway: {}", firewall.answer(host, answer)));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => thread::sleep(TICK),
        }
    }
}

fn ask(machine: &str, host: &str, open: usize, hours: u64) {
    let waiting = if open > 1 {
        format!("{open} waiting; ")
    } else {
        String::new()
    };
    say(&format!(
        "\x07gateway: \x1b[1;33m{machine} wants to reach {host}\x1b[0m ({waiting}{}s, then denied)\n\
         \x20        a allow {hours}h  A allow always  r allow this run  \
         d deny {hours}h  D deny always  R deny this run",
        ASK_TIMEOUT.as_secs()
    ));
}

/// Shows the number of open questions in the window title; the old title comes back after.
fn title(machine: &str, before: usize, now: usize) {
    let mut out = io::stdout().lock();
    // Save the title before the first question, restore it after the last.
    let text = match (before, now) {
        (_, 0) => "\x1b[23;0t".to_string(),
        (0, n) => format!("\x1b[22;0t\x1b]2;lazaret {machine}: {n} question(s)\x07"),
        (_, n) => format!("\x1b]2;lazaret {machine}: {n} question(s)\x07"),
    };
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}
