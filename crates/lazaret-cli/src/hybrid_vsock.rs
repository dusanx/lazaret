//! Connecting to a guest vsock port through Cloud Hypervisor's Unix socket
//! ("hybrid vsock"): send `CONNECT <port>\n`, expect `OK <host-port>\n`.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

const MAX_REPLY: usize = 64;

pub fn connect(socket: &Path, port: u32) -> Result<UnixStream, String> {
    let what = format!("connect to guest port {port} via {}", socket.display());
    let mut stream = UnixStream::connect(socket).map_err(|e| format!("{what}: {e}"))?;
    stream
        .write_all(format!("CONNECT {port}\n").as_bytes())
        .map_err(|e| format!("{what}: {e}"))?;

    // Read byte by byte so nothing after the reply line is consumed.
    let mut reply = Vec::new();
    let mut byte = [0u8; 1];
    while reply.len() < MAX_REPLY {
        match stream.read(&mut byte) {
            Ok(0) => return Err(format!("{what}: refused (is the VM running and ready?)")),
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) => reply.push(byte[0]),
            Err(e) => return Err(format!("{what}: {e}")),
        }
    }
    if !reply.starts_with(b"OK ") {
        return Err(format!(
            "{what}: unexpected reply {:?}",
            String::from_utf8_lossy(&reply)
        ));
    }
    Ok(stream)
}
