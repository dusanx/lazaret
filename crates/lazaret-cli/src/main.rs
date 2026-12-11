//! The `lazaret` command.

mod attach;
mod filter;
mod hybrid_vsock;

use std::path::Path;
use std::process::ExitCode;

use lazaret_proto::{CONTROL_PORT, Frame, read_frame, valid_session_name, write_frame};

const DEFAULT_TMUX_SESSION: &str = "main";

const USAGE: &str = "usage:
  lazaret attach [--tmux[=NAME]] <vsock-socket>
      open a terminal in the VM; with --tmux, attach to tmux session NAME
      (default main), creating it if needed
  lazaret stop <vsock-socket>
      power the VM off";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["attach", socket] => attach::run(Path::new(socket), None),
        ["attach", flag, socket] => match tmux_flag(flag) {
            Some(name) => attach::run(Path::new(socket), Some(name)),
            None => return usage(),
        },
        ["stop", socket] => stop(Path::new(socket)).map(|()| ExitCode::SUCCESS),
        _ => return usage(),
    };
    result.unwrap_or_else(|e| {
        eprintln!("lazaret: {e}");
        ExitCode::FAILURE
    })
}

fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

/// `--tmux` or `--tmux=NAME` with a valid name; None for anything else.
fn tmux_flag(flag: &str) -> Option<String> {
    let name = match flag.strip_prefix("--tmux") {
        Some("") => DEFAULT_TMUX_SESSION,
        Some(rest) => rest.strip_prefix('=')?,
        None => return None,
    };
    if !valid_session_name(name) {
        eprintln!("lazaret: invalid tmux session name {name:?} (1 to 32 of A-Z a-z 0-9 _ -)");
        return None;
    }
    Some(name.to_string())
}

fn stop(socket: &Path) -> Result<(), String> {
    let mut conn = hybrid_vsock::connect(socket, CONTROL_PORT)?;
    write_frame(&mut conn, &Frame::Shutdown).map_err(|e| format!("send shutdown: {e}"))?;
    // The guest powers off; wait for the connection to drop so the request has arrived.
    let _ = read_frame(&mut conn);
    eprintln!("lazaret: shutdown requested");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::tmux_flag;

    #[test]
    fn tmux_flags() {
        assert_eq!(tmux_flag("--tmux").as_deref(), Some("main"));
        assert_eq!(tmux_flag("--tmux=work").as_deref(), Some("work"));
        assert_eq!(tmux_flag("--tmux="), None);
        assert_eq!(tmux_flag("--tmux=a b"), None);
        assert_eq!(tmux_flag("--tmuxx"), None);
        assert_eq!(tmux_flag("--other"), None);
    }
}
