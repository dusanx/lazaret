//! The host side of the guest's network. The guest has no network card; its proxy port
//! reaches this gateway over vsock, one connection per proxy connection.
//!
//! Policy for now: open. Any public address may be reached; loopback, private, link-local
//! and other special addresses, and the host's own addresses, are always refused. Names are
//! resolved here, on the host, and the connection goes to the exact address that was checked.

mod addr;
mod http;

use std::fs;
use std::io::{self, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket,
};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use http::{MAX_HEAD, Request};
use lazaret_proto::GATEWAY_PORT;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Each uses two threads and four descriptors.
const MAX_CONNECTIONS: usize = 128;

/// Serves the gateway for the VM whose hybrid vsock socket is `vsock_socket`, forever.
pub fn serve(vsock_socket: &Path) -> Result<(), String> {
    // Cloud Hypervisor sends guest connections to host port P to "<socket>_P".
    let path = PathBuf::from(format!("{}_{GATEWAY_PORT}", vsock_socket.display()));
    let _ = fs::remove_file(&path);
    let listener =
        UnixListener::bind(&path).map_err(|e| format!("listen on {}: {e}", path.display()))?;
    log("open to public addresses; local and private addresses refused");
    let active = Arc::new(AtomicUsize::new(0));
    for conn in listener.incoming() {
        let Ok(conn) = conn else {
            // Out of descriptors, say: don't spin.
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::SeqCst);
            log("refused a connection: too many open");
            continue;
        }
        let done = Arc::clone(&active);
        let spawned = thread::Builder::new().spawn(move || {
            handle(conn);
            done.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            active.fetch_sub(1, Ordering::SeqCst);
            log("refused a connection: no thread for it");
        }
    }
    Ok(())
}

fn handle(mut guest: UnixStream) {
    let _ = guest.set_read_timeout(Some(HEAD_TIMEOUT));
    let (head, rest) = match read_head(&mut guest) {
        Ok(Some(parts)) => parts,
        Ok(None) => return,
        Err(e) => {
            reply_error(&mut guest, 400, "Bad Request", &e);
            log(&format!("refused: {e}"));
            return;
        }
    };
    let _ = guest.set_read_timeout(None);
    let request = match http::parse(&head) {
        Ok(r) => r,
        Err(e) => {
            reply_error(&mut guest, 400, "Bad Request", &e);
            log(&format!("refused: {e}: {}", escape(&head)));
            return;
        }
    };
    let (host, port) = match &request {
        Request::Connect { host, port } | Request::Http { host, port, .. } => (host.clone(), *port),
    };
    let (mut server, addr) = match open(&host, port) {
        Ok(ok) => ok,
        Err((code, reason, e)) => {
            reply_error(&mut guest, code, reason, &e);
            log(&format!("refused {host}:{port}: {e}"));
            return;
        }
    };
    let (sent, head_len) = match &request {
        Request::Connect { .. } => (
            guest.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n"),
            0,
        ),
        Request::Http { head, .. } => (server.write_all(head), head.len() as u64),
    };
    let sent = sent.and_then(|()| server.write_all(&rest));
    if sent.is_err() {
        return;
    }
    let (up, down) = splice(guest, server);
    log(&format!(
        "{host}:{port} ({}): {} up, {} down",
        addr.ip(),
        size(head_len + rest.len() as u64 + up),
        size(down)
    ));
}

/// A request head, and the bytes that came after it.
type Head = (Vec<u8>, Vec<u8>);

/// Reads up to the empty line ending the request head; None if the guest sent nothing.
fn read_head(guest: &mut UnixStream) -> Result<Option<Head>, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut searched: usize = 0;
    let deadline = Instant::now() + HEAD_TIMEOUT;
    loop {
        // Only the new bytes, and the three before them, can complete the end.
        let from = searched.saturating_sub(3);
        if let Some(end) = buf[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let end = from + end;
            let rest = buf.split_off(end + 4);
            buf.truncate(end);
            return Ok(Some((buf, rest)));
        }
        searched = buf.len();
        if buf.len() > MAX_HEAD {
            return Err("request head too long".into());
        }
        if Instant::now() > deadline {
            return Err("request head too slow".into());
        }
        match guest.read(&mut chunk) {
            Ok(0) if buf.is_empty() => return Ok(None),
            Ok(0) => return Err("connection closed inside the request".into()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => return Err(format!("reading request: {e}")),
        }
    }
}

type Refusal = (u16, &'static str, String);

/// Resolves `host`, keeps only public addresses, and connects to the first that answers.
fn open(host: &str, port: u16) -> Result<(TcpStream, SocketAddr), Refusal> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|_| (502, "Bad Gateway", "name does not resolve".to_string()))?
        .collect();
    let public: Vec<SocketAddr> = addrs
        .into_iter()
        .filter(|a| addr::is_public(a.ip()) && !is_own(a.ip()))
        .collect();
    if public.is_empty() {
        return Err((
            403,
            "Forbidden",
            "only local or private addresses (always refused)".into(),
        ));
    }
    let mut last = String::new();
    for addr in public {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => return Ok((s, addr)),
            Err(e) => last = format!("connect to {}: {e}", addr.ip()),
        }
    }
    Err((502, "Bad Gateway", last))
}

/// Is `ip` one of this host's own addresses? The kernel picks the source address of a route
/// to it; for an own address that is the address itself. Sends nothing.
fn is_own(ip: IpAddr) -> bool {
    let any: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let Ok(sock) = UdpSocket::bind((any, 0)) else {
        return true; // unsure: refuse
    };
    if sock.connect((ip, 9)).is_err() {
        return false; // no route at all
    }
    sock.local_addr().map_or(true, |a| a.ip() == ip)
}

/// Copies both ways until both sides are done; returns bytes sent up and down.
fn splice(guest: UnixStream, server: TcpStream) -> (u64, u64) {
    let (Ok(mut guest_read), Ok(mut server_write)) = (guest.try_clone(), server.try_clone()) else {
        return (0, 0);
    };
    let upload = thread::Builder::new().spawn(move || {
        let n = copy(&mut guest_read, &mut server_write);
        let _ = server_write.shutdown(Shutdown::Write);
        n
    });
    let Ok(upload) = upload else {
        return (0, 0);
    };
    let (mut server, mut guest) = (server, guest);
    let down = copy(&mut server, &mut guest);
    let _ = guest.shutdown(Shutdown::Write);
    let up = upload.join().unwrap_or(0);
    (up, down)
}

/// Copies until the end or an error; returns the bytes moved either way.
fn copy(from: &mut impl Read, to: &mut impl Write) -> u64 {
    let mut buf = [0u8; 16 * 1024];
    let mut total = 0;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return total,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return total,
        };
        if to.write_all(&buf[..n]).is_err() {
            return total;
        }
        total += n as u64;
    }
}

fn reply_error(guest: &mut UnixStream, code: u16, reason: &str, detail: &str) {
    let body = format!("lazaret gateway: {detail}\n");
    let _ = write!(
        guest,
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Writes a log line, ignoring errors: a closed terminal must not stop the gateway.
fn log(msg: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "gateway: {msg}");
    let _ = out.flush();
}

/// Guest bytes made safe for the host terminal, shortened.
fn escape(bytes: &[u8]) -> String {
    let mut s = String::new();
    for &b in bytes.iter().take(80) {
        match b {
            0x20..=0x7e => s.push(char::from(b)),
            b'\r' => s.push_str("\\r"),
            b'\n' => s.push_str("\\n"),
            _ => s.push_str(&format!("\\x{b:02x}")),
        }
    }
    if bytes.len() > 80 {
        s.push_str("...");
    }
    s
}

fn size(n: u64) -> String {
    match n {
        0..1_000 => format!("{n} B"),
        1_000..1_000_000 => format!("{:.1} kB", n as f64 / 1e3),
        _ => format!("{:.1} MB", n as f64 / 1e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_addresses_are_refused() {
        assert!(is_own(Ipv4Addr::LOCALHOST.into()));
        // A documentation address is never ours; without a default route it has no route.
        assert!(!is_own("192.0.2.1".parse().unwrap()));
    }
}
