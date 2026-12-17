//! The host side of the guest's network. The guest has no network card; its proxy port
//! reaches this gateway over vsock, one connection per proxy connection.
//!
//! The machine's firewall.toml decides each domain (firewall.rs); loopback, private,
//! link-local and other special addresses, and the host's own addresses, are always refused.
//! Names are resolved here, on the host, and the connection goes to the exact address that
//! was checked. A TLS tunnel must ask the server for the name it was opened for (sni.rs).
//!
//! Inside a Lazaret guest (a nested machine's gateway) there is no DNS and no network card:
//! each connection goes to the guest's own proxy instead, so the outer gateway decides it.
//!
//! Requests for a plain path (`/name/...`) are credential endpoints (bind.rs); a bound
//! host is reachable only through its endpoint.

mod addr;
mod bind;
pub mod firewall;
mod http;
mod policy;
mod sni;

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

pub use bind::{Binding, Bindings};
use firewall::{Firewall, Verdict};
use http::{MAX_HEAD, Request};
use lazaret_proto::{GATEWAY_PORT, GUEST_MARKER, GUEST_PROXY};
pub use policy::Policy;
use sni::Hello;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Each uses two threads and four descriptors.
const MAX_CONNECTIONS: usize = 128;

/// Serves the gateway for the VM whose hybrid vsock socket is `vsock_socket`, forever.
pub fn serve(
    vsock_socket: &Path,
    firewall: Arc<Firewall>,
    bindings: Arc<Bindings>,
) -> Result<(), String> {
    // Cloud Hypervisor sends guest connections to host port P to "<socket>_P".
    let path = PathBuf::from(format!("{}_{GATEWAY_PORT}", vsock_socket.display()));
    let _ = fs::remove_file(&path);
    let listener =
        UnixListener::bind(&path).map_err(|e| format!("listen on {}: {e}", path.display()))?;
    let upstream = Path::new(GUEST_MARKER).exists().then_some(GUEST_PROXY);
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
        let firewall = Arc::clone(&firewall);
        let bindings = Arc::clone(&bindings);
        let spawned = thread::Builder::new().spawn(move || {
            handle(conn, upstream, &firewall, &bindings);
            done.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            active.fetch_sub(1, Ordering::SeqCst);
            log("refused a connection: no thread for it");
        }
    }
    Ok(())
}

fn handle(mut guest: UnixStream, upstream: Option<&str>, firewall: &Firewall, bindings: &Bindings) {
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
        Request::Endpoint {
            method,
            path,
            headers,
        } => {
            match bind::handle(&mut guest, rest, method, path, headers, bindings, upstream) {
                bind::Outcome::Done(line) => log(&line),
                bind::Outcome::Refused((code, reason, why)) => {
                    reply_error(&mut guest, code, reason, &why);
                    log(&format!("refused {why}"));
                }
            }
            return;
        }
    };
    if let Request::Http { body: None, .. } = &request {
        let why = "a chunked body (only bodies with a Content-Length are passed on)";
        reply_error(
            &mut guest,
            411,
            "Length Required",
            &format!("{host}: {why}"),
        );
        log(&format!("refused {host}:{port}: {why}"));
        return;
    }
    if addr::never_reachable(&host) {
        let why = "only local or private addresses (always refused)";
        reply_error(&mut guest, 403, "Forbidden", &format!("{host}: {why}"));
        log(&format!("refused {host}:{port}: {why}"));
        return;
    }
    if bindings.bound(&host) {
        let why = "has a bound credential: only through its endpoint";
        reply_error(&mut guest, 403, "Forbidden", &format!("{host} {why}"));
        log(&format!("refused {host}:{port}: {why}"));
        return;
    }
    if let Verdict::Deny(why) = firewall.check(&host) {
        reply_error(&mut guest, 403, "Forbidden", &format!("{host}: {why}"));
        log(&format!("refused {host}:{port}: {why}"));
        return;
    }
    let opened = match upstream {
        Some(up) => through(up, &host, port),
        None => open(&host, port).map(|(s, a)| (s, a.ip().to_string())),
    };
    let (mut server, addr) = match opened {
        Ok(ok) => ok,
        Err((code, reason, e)) => {
            reply_error(&mut guest, code, reason, &e);
            log(&format!("refused {host}:{port}: {e}"));
            return;
        }
    };
    let (sent, head_len, tls_name, limit) = match &request {
        Request::Connect { .. } => (
            guest.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n"),
            0,
            Some(host.as_str()),
            None,
        ),
        Request::Http { head, body, .. } => {
            (server.write_all(head), head.len() as u64, None, *body)
        }
        Request::Endpoint { .. } => return,
    };
    if sent.is_err() {
        return;
    }
    let (up, down, refused) = splice(guest, server, rest, tls_name, limit);
    if let Some(why) = refused {
        log(&format!("refused {host}:{port}: {why}"));
        return;
    }
    log(&format!(
        "{host}:{port} ({addr}): {} up, {} down",
        size(head_len + up),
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
        .map_err(|_| (502, "Bad Gateway", "domain does not resolve".to_string()))?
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

/// Opens a tunnel to `host:port` through the proxy at `upstream`; the outer gateway decides.
/// Its refusals come back with their code and text.
fn through(upstream: &str, host: &str, port: u16) -> Result<(TcpStream, String), Refusal> {
    let bad = |e: String| (502, "Bad Gateway", e);
    let up: SocketAddr = upstream
        .parse()
        .map_err(|_| bad(format!("bad proxy {upstream}")))?;
    let mut server = TcpStream::connect_timeout(&up, CONNECT_TIMEOUT)
        .map_err(|e| bad(format!("connect to the outer gateway: {e}")))?;
    let target = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let ask = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    let head = server
        .set_read_timeout(Some(HEAD_TIMEOUT))
        .and_then(|()| server.write_all(ask.as_bytes()))
        .and_then(|()| reply_head(&mut server))
        .map_err(|e| bad(format!("outer gateway: {e}")))?;
    let code = head
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| bad("outer gateway: malformed reply".into()))?;
    if code == 200 {
        let _ = server.set_read_timeout(None);
        return Ok((server, "through the outer gateway".into()));
    }
    // Our gateway's refusals are short text bodies; show it, or the status line.
    let mut body = [0u8; 512];
    let n = server.read(&mut body).unwrap_or(0);
    let text = String::from_utf8_lossy(&body[..n]);
    let text = text
        .trim()
        .strip_prefix("lazaret gateway: ")
        .unwrap_or(text.trim());
    let shown = if text.is_empty() { head.as_str() } else { text };
    let detail = format!("outer gateway: {}", escape(shown.as_bytes()));
    Err(match code {
        400 => (400, "Bad Request", detail),
        403 => (403, "Forbidden", detail),
        _ => (502, "Bad Gateway", detail),
    })
}

/// Reads a reply head one byte at a time, so no tunnel bytes are taken; returns the status line.
fn reply_head(server: &mut TcpStream) -> io::Result<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > MAX_HEAD {
            return Err(io::Error::other("reply head too long"));
        }
        if server.read(&mut byte)? == 0 {
            return Err(io::Error::other("closed before replying"));
        }
        head.push(byte[0]);
    }
    let line = head.split(|&b| b == b'\r').next().unwrap_or_default();
    Ok(String::from_utf8_lossy(line).into_owned())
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

/// Copies both ways until both sides are done, starting with `first` (guest bytes already
/// read); returns bytes sent up and down, and why the tunnel was cut, if it was. With
/// `tls_name`, a TLS start must ask for that name before anything goes up.
/// Passes bytes both ways until both sides are done. With `limit`, only that many bytes go to
/// the server (one plain HTTP request's body); whatever the guest sends after is dropped.
fn splice(
    guest: UnixStream,
    server: TcpStream,
    first: Vec<u8>,
    tls_name: Option<&str>,
    limit: Option<u64>,
) -> (u64, u64, Option<String>) {
    let (Ok(mut guest_read), Ok(mut server_write)) = (guest.try_clone(), server.try_clone()) else {
        return (0, 0, None);
    };
    let tls_name = tls_name.map(str::to_string);
    let upload = thread::Builder::new().spawn(move || {
        let mut first = first;
        if let Some(name) = tls_name
            && let Err(why) = check_tls(&mut guest_read, &mut first, &name)
        {
            let _ = server_write.shutdown(Shutdown::Both);
            let _ = guest_read.shutdown(Shutdown::Both);
            return (0, Some(why));
        }
        if let Some(limit) = limit {
            first.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        }
        if server_write.write_all(&first).is_err() {
            let _ = server_write.shutdown(Shutdown::Both);
            return (0, None);
        }
        if let Some(limit) = limit {
            let left = limit - first.len() as u64;
            let n = first.len() as u64 + copy(&mut (&mut guest_read).take(left), &mut server_write);
            // Read and drop the rest: a socket closed with unread bytes resets, and the
            // reply could be lost. Not shut down for writing: some servers take that as an abort.
            copy(&mut guest_read, &mut io::sink());
            return (n, None);
        }
        let n = first.len() as u64 + copy(&mut guest_read, &mut server_write);
        let _ = server_write.shutdown(Shutdown::Write);
        (n, None)
    });
    let Ok(upload) = upload else {
        return (0, 0, None);
    };
    let (mut server, mut guest) = (server, guest);
    let down = copy(&mut server, &mut guest);
    let _ = guest.shutdown(Shutdown::Write);
    let (up, refused) = upload.join().unwrap_or((0, None));
    (up, down, refused)
}

/// Reads the tunnel's first bytes into `buf` until it is clear whether they are TLS, and if
/// so, that the ClientHello asks for `name` (no name only for an IP address).
fn check_tls(guest: &mut UnixStream, buf: &mut Vec<u8>, name: &str) -> Result<(), String> {
    let mut chunk = [0u8; 4096];
    loop {
        match sni::client_hello(buf) {
            None => {}
            Some(Hello::NotTls) => return Ok(()),
            Some(Hello::Name(Some(n))) if n == name => return Ok(()),
            Some(Hello::Name(Some(n))) => {
                return Err(format!(
                    "TLS asked for another domain: {}",
                    escape(n.as_bytes())
                ));
            }
            Some(Hello::Name(None)) if name.parse::<IpAddr>().is_ok() => return Ok(()),
            Some(Hello::Name(None)) => return Err("TLS without a domain (no SNI)".into()),
            Some(Hello::Bad(why)) => return Err(why.into()),
        }
        if buf.len() > sni::MAX_HELLO + 1024 {
            return Err("ClientHello too large".into());
        }
        match guest.read(&mut chunk) {
            Ok(0) if buf.is_empty() => return Ok(()),
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            _ => return Err("closed inside the ClientHello".into()),
        }
    }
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
    use std::net::TcpListener;

    #[test]
    fn own_addresses_are_refused() {
        assert!(is_own(Ipv4Addr::LOCALHOST.into()));
        // A documentation address is never ours; without a default route it has no route.
        assert!(!is_own("192.0.2.1".parse().unwrap()));
    }

    /// A fake outer gateway: checks the CONNECT line, then sends `reply` and echoes.
    fn outer(reply: &'static str, expect: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                s.read_exact(&mut b).unwrap();
                head.push(b[0]);
            }
            assert!(head.starts_with(expect.as_bytes()), "{head:?}");
            s.write_all(reply.as_bytes()).unwrap();
            let mut buf = [0u8; 64];
            let n = s.read(&mut buf).unwrap();
            s.write_all(&buf[..n]).unwrap();
        });
        addr
    }

    fn tls_check(start: &[u8], name: &str) -> Result<(), String> {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        a.write_all(start).unwrap();
        drop(a);
        let mut buf = Vec::new();
        let r = check_tls(&mut b, &mut buf, name);
        if r.is_ok() {
            assert_eq!(buf, start);
        }
        r
    }

    #[test]
    fn tls_must_ask_for_the_tunnel_name() {
        use crate::sni::tests::{hello, sni};
        assert!(tls_check(&hello(&[sni("example.com")]), "example.com").is_ok());
        assert!(tls_check(&hello(&[sni("other.com")]), "example.com").is_err());
        assert!(tls_check(&hello(&[]), "example.com").is_err());
        assert!(tls_check(&hello(&[]), "93.184.215.14").is_ok());
        assert!(tls_check(b"SSH-2.0-OpenSSH\r\n", "example.com").is_ok());
        let h = hello(&[sni("example.com")]);
        assert!(tls_check(&h[..20], "example.com").is_err());
        assert!(tls_check(b"", "example.com").is_ok());
    }

    #[test]
    fn plain_http_passes_one_request_only() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 1024];
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
            got
        });
        let (mut guest, ours) = UnixStream::pair().unwrap();
        let to_server = TcpStream::connect(addr).unwrap();
        // The body, then a second request already read with the head.
        let first = b"hello GET / HTTP/1.1\r\nHost: other.example\r\n\r\n".to_vec();
        let gateway = thread::spawn(move || splice(ours, to_server, first, None, Some(5)));
        guest
            .write_all(b"GET / HTTP/1.1\r\nHost: third.example\r\n\r\n")
            .unwrap();
        assert_eq!(server.join().unwrap(), b"hello");
        let mut reply = Vec::new();
        guest.read_to_end(&mut reply).unwrap();
        assert!(reply.ends_with(b"\r\n\r\nok"));
        drop(guest);
        let (up, _, refused) = gateway.join().unwrap();
        assert_eq!((up, refused), (5, None));
    }

    #[test]
    fn tunnels_through_the_outer_gateway() {
        let up = outer(
            "HTTP/1.1 200 Connection established\r\n\r\n",
            "CONNECT example.com:443 ",
        );
        let (mut s, shown) = through(&up, "example.com", 443).unwrap();
        assert_eq!(shown, "through the outer gateway");
        s.write_all(b"hello").unwrap();
        let mut buf = [0u8; 5];
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
    }

    #[test]
    fn ipv6_targets_get_brackets() {
        let up = outer("HTTP/1.1 200 OK\r\n\r\n", "CONNECT [2001:db8::1]:80 ");
        assert!(through(&up, "2001:db8::1", 80).is_ok());
    }

    #[test]
    fn outer_refusals_come_through() {
        let body = "lazaret gateway: only local or private addresses (always refused)\n";
        let reply = format!(
            "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let up = outer(reply.leak(), "CONNECT 10.0.0.1:22 ");
        let Err((code, _, detail)) = through(&up, "10.0.0.1", 22) else {
            panic!("tunnel opened");
        };
        assert_eq!(code, 403);
        assert_eq!(
            detail,
            "outer gateway: only local or private addresses (always refused)"
        );
    }

    #[test]
    fn no_outer_gateway() {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = free.local_addr().unwrap().to_string();
        drop(free);
        let Err((code, _, _)) = through(&addr, "example.com", 443) else {
            panic!("tunnel opened");
        };
        assert_eq!(code, 502);
    }
}
