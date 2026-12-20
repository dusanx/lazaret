//! The program a terminal session runs, as the normal user: a login shell, or tmux attached
//! to a named session.

use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::process::Command;

use rustix::process::{ioctl_tiocsctty, setsid};

use crate::{Context, Res, user};

/// When the user's login shell in /etc/passwd is missing or unusable.
const FALLBACK_SHELL: &str = "/bin/bash";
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
            let mut c = as_user(&login_shell());
            c.arg("-l");
            c
        }
        Some(name) => {
            let mut c = as_user(TMUX);
            c.args(["new-session", "-A", "-s", name]);
            c
        }
    };
    cmd.stdin(tty.try_clone().ctx("dup terminal fd")?)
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

/// The user's boot script, run once per start when the machine is ready.
pub const BOOT_SCRIPT: &str = "/home/user/.config/lazaret/boot";
pub const BOOT_SESSION: &str = "boot";

/// Starts the boot script, if there is one, in a detached tmux session through the login
/// shell. The session stays after the script ends, so its last output can be read.
pub fn boot_script() -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::metadata(BOOT_SCRIPT) else {
        return false;
    };
    let shell = login_shell();
    let mut cmd = as_user(TMUX);
    cmd.args(["new-session", "-d", "-s", BOOT_SESSION, &shell, "-l"]);
    // Not executable: the login shell reads it, as for a plain list of commands.
    if meta.permissions().mode() & 0o111 != 0 {
        cmd.args(["-c", "exec \"$0\"", BOOT_SCRIPT]);
    } else {
        cmd.arg(BOOT_SCRIPT);
    }
    cmd.args([
        ";",
        "set-option",
        "-t",
        BOOT_SESSION,
        "remain-on-exit",
        "on",
    ]);
    match crate::children::output(&mut cmd, "tmux new-session", 0) {
        Ok((0, _)) => true,
        Ok((status, _)) => {
            println!("lazaret-init: boot script: tmux failed with status {status}");
            false
        }
        Err(e) => {
            println!("lazaret-init: boot script: {e}");
            false
        }
    }
}

/// Names of the user's tmux sessions (none if no tmux server runs).
pub fn tmux_sessions() -> Vec<String> {
    let mut cmd = as_user(TMUX);
    cmd.args(["list-sessions", "-F", "#{session_name}"]);
    match crate::children::output(&mut cmd, "tmux list-sessions", 64 * 1024) {
        Ok((0, out)) => String::from_utf8_lossy(&out)
            .lines()
            .filter(|n| lazaret_proto::valid_session_name(n))
            .take(lazaret_proto::MAX_SESSIONS)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// `program` set up to run as the normal user, in its home, with its environment.
fn as_user(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("HOME", user::HOME)
        .env("USER", user::NAME)
        .env("LOGNAME", user::NAME)
        .env("SHELL", login_shell())
        .env("TERM", TERM)
        .env("LANG", locale())
        .env("PATH", PATH)
        .envs(proxy_env())
        .envs(crate::setup::env().iter().map(|(n, v)| (n, v)))
        .current_dir(user::HOME);
    // Not Command::uid: it drops all supplementary groups (docker, kvm, ...).
    let groups = user_groups();
    // Plain syscalls only, in the forked child, which has a single thread.
    #[allow(unsafe_code)]
    unsafe {
        cmd.pre_exec(move || {
            use rustix::process::{Gid, Uid};
            use rustix::thread::{set_thread_groups, set_thread_res_gid, set_thread_res_uid};
            let (uid, gid) = (Uid::from_raw(user::UID), Gid::from_raw(user::GID));
            set_thread_groups(&groups)?;
            set_thread_res_gid(gid, gid, gid)?;
            set_thread_res_uid(uid, uid, uid)?;
            Ok(())
        });
    }
    cmd
}

/// LANG from /etc/default/locale (update-locale writes it), else C.UTF-8, which is built
/// into glibc. tmux shows UTF-8 only when the locale says so.
fn locale() -> String {
    let text = std::fs::read_to_string("/etc/default/locale").unwrap_or_default();
    default_lang(&text).unwrap_or("C.UTF-8").to_string()
}

fn default_lang(text: &str) -> Option<&str> {
    let value = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("LANG="))?
        .trim_matches('"');
    let sane = !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.@-".contains(&b));
    sane.then_some(value)
}

/// The user's login shell from /etc/passwd (chsh changes it), if it is an executable file.
fn login_shell() -> String {
    use std::os::unix::fs::PermissionsExt;
    let text = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let shell = text
        .lines()
        .find(|l| l.split(':').next() == Some(user::NAME))
        .and_then(|l| l.split(':').nth(6))
        .unwrap_or("");
    let usable = shell.starts_with('/')
        && std::fs::metadata(shell)
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if usable { shell } else { FALLBACK_SHELL }.to_string()
}

/// The user's supplementary groups, from /etc/group.
fn user_groups() -> Vec<rustix::process::Gid> {
    let text = std::fs::read_to_string("/etc/group").unwrap_or_default();
    let mut gids: Vec<u32> = text
        .lines()
        .filter_map(|line| {
            let mut f = line.split(':');
            let (_, _, gid, members) = (f.next()?, f.next()?, f.next()?, f.next()?);
            members
                .split(',')
                .any(|m| m == user::NAME)
                .then(|| gid.parse().ok())
                .flatten()
        })
        .collect();
    gids.push(user::GID);
    gids.sort_unstable();
    gids.dedup();
    gids.into_iter()
        .map(rustix::process::Gid::from_raw)
        .collect()
}

/// Proxy settings for proxy-aware tools (the base image sets the same in /etc/profile.d).
fn proxy_env() -> [(&'static str, String); 7] {
    let proxy = format!("http://{}", crate::net::PROXY_ADDR);
    let local = "localhost,127.0.0.1,::1".to_string();
    [
        ("http_proxy", proxy.clone()),
        ("https_proxy", proxy.clone()),
        ("HTTP_PROXY", proxy.clone()),
        ("HTTPS_PROXY", proxy),
        ("no_proxy", local.clone()),
        ("NO_PROXY", local),
        // Node's built-in fetch ignores the variables above without it (Node 24 and later).
        ("NODE_USE_ENV_PROXY", "1".into()),
    ]
}

#[cfg(test)]
mod tests {
    use super::default_lang;

    #[test]
    fn default_locale() {
        assert_eq!(default_lang("LANG=en_US.UTF-8\n"), Some("en_US.UTF-8"));
        assert_eq!(
            default_lang("# x\nLANG=\"sr_RS.UTF-8@latin\"\n"),
            Some("sr_RS.UTF-8@latin")
        );
        for bad in [
            "",
            "LANG=\n",
            "LC_ALL=en_US.UTF-8\n",
            "LANG=$(reboot)\n",
            "LANG=a b\n",
        ] {
            assert_eq!(default_lang(bad), None, "{bad}");
        }
    }
}
