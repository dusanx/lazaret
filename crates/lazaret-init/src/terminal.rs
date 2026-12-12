//! Terminal sessions over vsock: one pseudo-terminal and login shell per connection.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};
use std::thread;

use lazaret_proto::{Frame, read_frame, write_frame};
use rustix::fs::{Gid, Uid, fchown};
use rustix::net::{Shutdown, shutdown};
use rustix::process::{Pid, Signal};
use rustix::pty::{OpenptFlags, ioctl_tiocgptpeer, openpt, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};

use crate::{Context, Res, children, shell, user, vsock};

const READ_BUF: usize = 16 * 1024;

/// Accepts terminal connections forever, one thread per session.
pub fn serve(listener: OwnedFd) {
    loop {
        match vsock::accept(&listener) {
            Ok(conn) => {
                let spawned = thread::Builder::new().spawn(move || {
                    if let Err(e) = session(conn) {
                        println!("lazaret-init: terminal session: {e}");
                    }
                });
                if let Err(e) = spawned {
                    println!("lazaret-init: terminal session: {e}");
                }
            }
            Err(e) => {
                println!("lazaret-init: {e}");
                thread::sleep(crate::net::ACCEPT_PAUSE);
            }
        }
    }
}

fn session(mut conn: File) -> Res<()> {
    // The host says what to run before anything starts.
    let (cols, rows, tmux) = match read_frame(&mut conn) {
        Ok(Some(Frame::Open { cols, rows, tmux })) => (cols, rows, tmux),
        Ok(Some(other)) => return Err(format!("expected Open, got {other:?}")),
        Ok(None) => return Ok(()),
        Err(e) => return Err(format!("reading Open: {e}")),
    };

    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let master = openpt(flags).ctx("open pty")?;
    unlockpt(&master).ctx("unlock pty")?;
    let slave = ioctl_tiocgptpeer(&master, flags).ctx("open pty peer")?;
    // The session's user owns its terminal (devpts already sets group tty, mode 0620).
    fchown(
        &slave,
        Some(Uid::from_raw(user::UID)),
        Some(Gid::from_raw(user::TTY_GID)),
    )
    .ctx("chown pty")?;
    set_size(&master, cols, rows)?;

    let mut cmd = shell::command(slave, tmux.as_deref())?;
    let (pid, exited) = children::spawn_watched(&mut cmd, "start shell")?;
    // Close our copies of the pty peer, so reads on the master end when the shell's side closes.
    drop(cmd);

    let master = File::from(master);
    let writer = Arc::new(Mutex::new(conn.try_clone().ctx("dup vsock fd")?));
    {
        let master = master.try_clone().ctx("dup pty fd")?;
        thread::spawn(move || host_to_pty(conn, master, pid));
    }

    pty_to_host(master, &writer);
    let status = exited.recv().ctx("wait for shell")?;
    let mut conn = writer.lock().unwrap_or_else(|e| e.into_inner());
    let _ = write_frame(&mut *conn, &Frame::Exit(status));
    let _ = shutdown(&*conn, Shutdown::Both);
    Ok(())
}

/// Copies shell output to the host until the pty closes.
fn pty_to_host(mut master: File, writer: &Mutex<File>) {
    let mut buf = vec![0u8; READ_BUF];
    loop {
        match master.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                let mut conn = writer.lock().unwrap_or_else(|e| e.into_inner());
                if write_frame(&mut *conn, &Frame::Data(buf[..n].to_vec())).is_err() {
                    // Host is gone; the other direction hangs up the shell.
                    return;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            // EIO: every process holding the pty peer has closed it.
            Err(_) => return,
        }
    }
}

/// Applies host input and resizes; hangs up the shell when the host goes away.
fn host_to_pty(mut conn: File, mut master: File, pid: Pid) {
    loop {
        match read_frame(&mut conn) {
            Ok(Some(Frame::Data(bytes))) => {
                if master.write_all(&bytes).is_err() {
                    return;
                }
            }
            Ok(Some(Frame::Resize { cols, rows })) => {
                let _ = set_size(&master, cols, rows);
            }
            Ok(Some(other)) => {
                println!("lazaret-init: terminal: unexpected {other:?}, closing");
                break;
            }
            Ok(None) => break,
            Err(e) => {
                println!("lazaret-init: terminal: {e}");
                break;
            }
        }
    }
    children::signal(pid, Signal::HUP);
}

fn set_size(master: impl std::os::fd::AsFd, cols: u16, rows: u16) -> Res<()> {
    let size = Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(master, size).ctx("set terminal size")
}
