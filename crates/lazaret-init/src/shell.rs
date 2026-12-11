//! The program a terminal session runs, as the normal user: a login shell, or tmux attached
//! to a named session.

use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::process::Command;

use rustix::process::{ioctl_tiocsctty, setsid};

use crate::{Context, Res, user};

const SHELL: &str = "/bin/bash";
const TMUX: &str = "/usr/bin/tmux";
const PATH: &str = "/usr/local/bin:/usr/bin:/bin";
// Fixed for now; later the host can tell us its own.
const TERM: &str = "xterm-256color";

/// A login shell, or tmux attached to session `tmux` (created if missing), with `tty` as
/// stdin, stdout, stderr and controlling terminal, in its own session.
/// The session name must already be validated (`lazaret_proto::valid_session_name`).
pub fn command(tty: OwnedFd, tmux: Option<&str>) -> Res<Command> {
    let mut cmd = match tmux {
        None => {
            let mut c = Command::new(SHELL);
            c.arg("-l");
            c
        }
        Some(name) => {
            let mut c = Command::new(TMUX);
            c.args(["new-session", "-A", "-s", name]);
            c
        }
    };
    cmd.env_clear()
        .env("HOME", user::HOME)
        .env("USER", user::NAME)
        .env("LOGNAME", user::NAME)
        .env("SHELL", SHELL)
        .env("TERM", TERM)
        .env("PATH", PATH)
        .current_dir(user::HOME)
        .uid(user::UID)
        .gid(user::GID)
        .stdin(tty.try_clone().ctx("dup terminal fd")?)
        .stdout(tty.try_clone().ctx("dup terminal fd")?)
        .stderr(tty);

    // pre_exec is unsafe because the closure runs in the forked child; it only makes
    // two plain syscalls (no allocation, no locks), which is allowed there.
    #[allow(unsafe_code)]
    unsafe {
        cmd.pre_exec(|| {
            setsid()?;
            ioctl_tiocsctty(rustix::stdio::stdin())?;
            Ok(())
        });
    }
    Ok(cmd)
}
