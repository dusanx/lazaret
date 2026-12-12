//! Child processes. As PID 1 we inherit every orphan, so one loop reaps them all and
//! hands the exit status of watched children to whoever waits for it.
//!
//! Reaping happens only while holding `WATCHED`. So while a pid is in the map it has
//! not been reaped and cannot have been reused, which makes `signal` safe.

use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use rustix::io::Errno;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, WaitOptions, WaitStatus, kill_process, wait, waitid,
};

use crate::{Context, Res};

static WATCHED: Mutex<BTreeMap<i32, Sender<i32>>> = Mutex::new(BTreeMap::new());
static SPAWNED: Condvar = Condvar::new();

fn watched() -> MutexGuard<'static, BTreeMap<i32, Sender<i32>>> {
    // A panic powers the guest off (or aborts, in release builds): poisoning never matters.
    WATCHED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts `cmd`; the receiver gets its exit status (128 + signal if killed).
pub fn spawn_watched(cmd: &mut Command, what: &str) -> Res<(Pid, Receiver<i32>)> {
    let (child, rx) = spawn(cmd, what)?;
    Ok((Pid::from_child(&child), rx))
}

/// Runs `cmd` to the end; returns its exit status and at most `limit` bytes of its output.
pub fn output(cmd: &mut Command, what: &str, limit: u64) -> Res<(i32, Vec<u8>)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (mut child, rx) = spawn(cmd, what)?;
    let mut out = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        // Dropping the pipe after `limit` bytes stops a child that writes more.
        let _ = stdout.take(limit).read_to_end(&mut out);
    }
    let status = rx.recv().ctx(what)?;
    Ok((status, out))
}

fn spawn(cmd: &mut Command, what: &str) -> Res<(std::process::Child, Receiver<i32>)> {
    let mut map = watched();
    let child = cmd.spawn().ctx(what)?;
    let pid = Pid::from_child(&child);
    let (tx, rx) = channel();
    map.insert(pid.as_raw_nonzero().get(), tx);
    SPAWNED.notify_one();
    Ok((child, rx))
}

/// Sends `sig` to a watched child, unless it has already exited.
pub fn signal(pid: Pid, sig: Signal) {
    let map = watched();
    if map.contains_key(&pid.as_raw_nonzero().get()) {
        let _ = kill_process(pid, sig);
    }
}

/// Reaps children forever.
pub fn reap_forever() -> ! {
    loop {
        // Block until some child has exited, without reaping it yet.
        match waitid(WaitId::All, WaitIdOptions::EXITED | WaitIdOptions::NOWAIT) {
            Ok(_) | Err(Errno::INTR) => reap_ready(),
            Err(Errno::CHILD) => {
                let mut map = watched();
                while map.is_empty() {
                    map = SPAWNED.wait(map).unwrap_or_else(|e| e.into_inner());
                }
                drop(map);
                // A child may have been spawned since waitid; wait a moment and retry.
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                println!("lazaret-init: waitid: {e}");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

fn reap_ready() {
    let mut map = watched();
    while let Ok(Some((pid, status))) = wait(WaitOptions::NOHANG) {
        if let Some(tx) = map.remove(&pid.as_raw_nonzero().get()) {
            let _ = tx.send(exit_code(status));
        }
    }
}

fn exit_code(status: WaitStatus) -> i32 {
    status
        .exit_status()
        .unwrap_or_else(|| 128 + status.terminating_signal().unwrap_or(0))
}
