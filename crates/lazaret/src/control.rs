//! Requests on the guest's control port.

use std::path::Path;
use std::time::Duration;

use lazaret_proto::{CONTROL_PORT, Frame, SetupItem, read_frame, write_frame};

use crate::hybrid_vsock;

const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

pub fn shutdown(socket: &Path) -> Result<(), String> {
    let mut conn = hybrid_vsock::connect(socket, CONTROL_PORT)?;
    write_frame(&mut conn, &Frame::Shutdown).map_err(|e| format!("send shutdown: {e}"))
}

/// Sets the guest's clock to this computer's.
pub fn time(socket: &Path) -> Result<(), String> {
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos() as u64;
    let mut conn = hybrid_vsock::connect(socket, CONTROL_PORT)?;
    write_frame(&mut conn, &Frame::Time(ns)).map_err(|e| format!("send time: {e}"))
}

/// Sends what credential binding needs inside, and waits until init has applied it.
pub fn setup(socket: &Path, items: Vec<SetupItem>) -> Result<(), String> {
    let mut conn = hybrid_vsock::connect(socket, CONTROL_PORT)?;
    conn.set_read_timeout(Some(REPLY_TIMEOUT))
        .map_err(|e| e.to_string())?;
    write_frame(&mut conn, &Frame::Setup(items)).map_err(|e| e.to_string())?;
    match read_frame(&mut conn) {
        Ok(Some(Frame::SetupDone)) => Ok(()),
        Ok(other) => Err(format!("unexpected reply {other:?}")),
        Err(e) => Err(e.to_string()),
    }
}

/// Asks init to start the user's boot script; true if there was one.
pub fn boot(socket: &Path) -> Result<bool, String> {
    let mut conn = hybrid_vsock::connect(socket, CONTROL_PORT)?;
    conn.set_read_timeout(Some(REPLY_TIMEOUT))
        .map_err(|e| e.to_string())?;
    write_frame(&mut conn, &Frame::Boot).map_err(|e| e.to_string())?;
    match read_frame(&mut conn) {
        Ok(Some(Frame::Booted(started))) => Ok(started),
        Ok(other) => Err(format!("unexpected reply {other:?}")),
        Err(e) => Err(e.to_string()),
    }
}

/// The guest's tmux sessions (names are checked on decoding).
pub fn sessions(socket: &Path) -> Result<Vec<String>, String> {
    let mut conn = hybrid_vsock::connect(socket, CONTROL_PORT)?;
    conn.set_read_timeout(Some(REPLY_TIMEOUT))
        .map_err(|e| e.to_string())?;
    write_frame(&mut conn, &Frame::ListSessions).map_err(|e| e.to_string())?;
    match read_frame(&mut conn) {
        Ok(Some(Frame::Sessions(names))) => Ok(names),
        Ok(other) => Err(format!("unexpected reply {other:?}")),
        Err(e) => Err(e.to_string()),
    }
}
