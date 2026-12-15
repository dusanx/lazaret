//! An interactive terminal session in the guest. Guest output is filtered (I13);
//! LAZARET_FILTER_LOG=<file> records what the filter drops.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use lazaret_proto::{Frame, MAX_PAYLOAD, TERMINAL_PORT, read_frame, write_frame};
use rustix::termios::{OptionalActions, Termios, isatty, tcgetattr, tcgetwinsize, tcsetattr};

use crate::filter::Filter;
use crate::hybrid_vsock;

const RESIZE_POLL: Duration = Duration::from_millis(250);

/// The terminal settings to restore, also from the panic hook.
static SAVED: OnceLock<Termios> = OnceLock::new();

/// Opens a session running a login shell, or attached to tmux session `tmux`.
pub fn run(socket: &Path, tmux: Option<String>, clipboard: bool) -> Result<ExitCode, String> {
    if !isatty(io::stdin()) {
        return Err("attach needs a terminal".into());
    }
    let mut conn = hybrid_vsock::connect(socket, TERMINAL_PORT)?;
    let (cols, rows) = size();
    write_frame(&mut conn, &Frame::Open { cols, rows, tmux })
        .map_err(|e| format!("open session: {e}"))?;
    let writer = Arc::new(Mutex::new(conn.try_clone().map_err(|e| e.to_string())?));
    let raw = RawMode::enter()?;
    {
        let writer = Arc::clone(&writer);
        thread::spawn(move || stdin_to_guest(&writer));
    }
    {
        let writer = Arc::clone(&writer);
        thread::spawn(move || forward_resizes(&writer));
    }

    let (status, copies) = guest_to_stdout(conn, filter_log()?, clipboard);
    drop(raw);
    if !matches!(status, Ok(Some(_))) {
        // Cut off mid-session: leave the alternate screen a full-screen program was using.
        print_flush("\x1b[?1049l");
    }
    if copies > 0 {
        eprintln!("The guest set the host clipboard {copies} time(s) in this session.");
    }
    match status {
        Ok(Some(code)) => Ok(ExitCode::from(code.clamp(0, 255) as u8)),
        Ok(None) => Err("connection closed by the guest".into()),
        Err(e) => Err(e),
    }
}

fn filter_log() -> Result<Option<Box<dyn Write + Send>>, String> {
    let Some(path) = std::env::var_os("LAZARET_FILTER_LOG") else {
        return Ok(None);
    };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", Path::new(&path).display()))?;
    Ok(Some(Box::new(io::LineWriter::new(file))))
}

/// Writes filtered guest output until the session ends; returns the shell's exit status,
/// and how many clipboard writes passed.
fn guest_to_stdout(
    conn: UnixStream,
    log: Option<Box<dyn Write + Send>>,
    clipboard: bool,
) -> (Result<Option<i32>, String>, u64) {
    let mut filter = Filter::new(log, clipboard);
    let status = copy_out(conn, &mut filter);
    (status, filter.clipboard_writes())
}

fn copy_out(mut conn: UnixStream, filter: &mut Filter) -> Result<Option<i32>, String> {
    let mut stdout = io::stdout().lock();
    let mut out = Vec::with_capacity(MAX_PAYLOAD);
    loop {
        match read_frame(&mut conn) {
            Ok(Some(Frame::Data(bytes))) => {
                out.clear();
                filter.push(&bytes, &mut out);
                stdout.write_all(&out).map_err(|e| e.to_string())?;
                stdout.flush().map_err(|e| e.to_string())?;
            }
            Ok(Some(Frame::Exit(code))) => return Ok(Some(code)),
            Ok(Some(other)) => return Err(format!("unexpected frame from guest: {other:?}")),
            Ok(None) => return Ok(None),
            Err(e) => return Err(format!("reading from guest: {e}")),
        }
    }
}

fn stdin_to_guest(writer: &Mutex<UnixStream>) {
    let mut stdin = io::stdin().lock();
    let mut buf = vec![0u8; MAX_PAYLOAD];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if !send(writer, &Frame::Data(buf[..n].to_vec())) {
                    return;
                }
            }
        }
    }
}

/// Polls the window size instead of handling SIGWINCH, which needs no signal handler.
fn forward_resizes(writer: &Mutex<UnixStream>) {
    let mut last = size();
    loop {
        thread::sleep(RESIZE_POLL);
        let now = size();
        if now != last {
            last = now;
            if !send(
                writer,
                &Frame::Resize {
                    cols: now.0,
                    rows: now.1,
                },
            ) {
                return;
            }
        }
    }
}

fn send(writer: &Mutex<UnixStream>, frame: &Frame) -> bool {
    let mut conn = writer.lock().unwrap_or_else(|e| e.into_inner());
    write_frame(&mut *conn, frame).is_ok()
}

fn size() -> (u16, u16) {
    tcgetwinsize(io::stdout())
        .map(|w| (w.ws_col, w.ws_row))
        .unwrap_or((80, 24))
}

/// Puts the local terminal in raw mode and restores it on drop (and on panic).
struct RawMode;

impl RawMode {
    fn enter() -> Result<RawMode, String> {
        let saved = tcgetattr(io::stdin()).map_err(|e| format!("read terminal settings: {e}"))?;
        let mut raw = saved.clone();
        raw.make_raw();
        let _ = SAVED.set(saved);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            previous(info);
        }));
        tcsetattr(io::stdin(), OptionalActions::Now, &raw)
            .map_err(|e| format!("set raw mode: {e}"))?;
        Ok(RawMode)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        restore();
    }
}

/// Restores the terminal settings and turns off modes the guest may have left on
/// (mouse reporting, bracketed paste, application keys, hidden cursor, colours).
fn restore() {
    if let Some(saved) = SAVED.get() {
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, saved);
    }
    print_flush(
        "\x1b[0m\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1015l\x1b[?2004l\x1b[?1l\x1b>\x1b[?25h",
    );
}

fn print_flush(s: &str) {
    let mut out = io::stdout();
    let _ = out.write_all(s.as_bytes());
    let _ = out.flush();
}
