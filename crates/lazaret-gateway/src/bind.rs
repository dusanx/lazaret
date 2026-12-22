//! Credential endpoints. The guest sends plain HTTP to `/<name>/...` with a placeholder
//! where the credential goes; the gateway checks the request, puts the real value in that
//! one header, and sends it to the bound host over TLS. The real value never reaches the
//! guest: nothing else is replaced, and the value is removed from responses.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::http::MAX_HEAD;
use crate::policy::Policy;
use crate::{CONNECT_TIMEOUT, HEAD_TIMEOUT, Refusal, escape, open, size};

/// Largest request body (the Messages API takes up to 32 MB).
const MAX_BODY: usize = 32 << 20;
/// All request bodies held at once, so a guest can't fill the host's memory.
const MAX_BUFFERED: usize = 256 << 20;
/// A model may think for minutes before the first byte.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(600);

/// Requests to `/name/...` go to `https://host/...`, with `header: scheme placeholder`
/// replaced by `scheme secret`.
pub struct Binding {
    pub name: String,
    pub host: String,
    /// Lowercase header name, like "authorization".
    pub header: String,
    /// What comes before the value, like "Bearer ".
    pub scheme: String,
    pub placeholder: String,
    pub secret: String,
    /// Other headers that carry credentials for this host (lowercase): refused, so the guest
    /// can't bring its own.
    pub refuse_headers: Vec<String>,
    pub policy: Policy,
}

pub struct Bindings {
    list: Vec<Binding>,
    tls: Option<Arc<ClientConfig>>,
    buffered: AtomicUsize,
    /// Most requests per minute through all endpoints; 0: no limit.
    per_minute: usize,
    recent: Mutex<VecDeque<Instant>>,
    requests: AtomicU64,
    tokens_in: AtomicU64,
    tokens_out: AtomicU64,
}

impl Bindings {
    pub fn none() -> Self {
        Bindings {
            list: Vec::new(),
            tls: None,
            buffered: AtomicUsize::new(0),
            per_minute: 0,
            recent: Mutex::new(VecDeque::new()),
            requests: AtomicU64::new(0),
            tokens_in: AtomicU64::new(0),
            tokens_out: AtomicU64::new(0),
        }
    }

    /// Loads the system's certificate authorities, unless `nested` (requests then go to the
    /// outer machine's endpoint, which makes the TLS connection).
    pub fn new(list: Vec<Binding>, nested: bool, per_minute: usize) -> Result<Self, String> {
        let tls = if list.is_empty() || nested {
            None
        } else {
            Some(Arc::new(tls_config()?))
        };
        Ok(Bindings {
            list,
            tls,
            per_minute,
            ..Bindings::none()
        })
    }

    /// Requests and tokens so far, if any request was made.
    pub fn summary(&self) -> Option<String> {
        let n = self.requests.load(Ordering::SeqCst);
        (n > 0).then(|| {
            format!(
                "credential endpoints: {n} request{}, {} tokens in, {} out",
                if n == 1 { "" } else { "s" },
                tokens(self.tokens_in.load(Ordering::SeqCst)),
                tokens(self.tokens_out.load(Ordering::SeqCst))
            )
        })
    }

    /// False when the last minute already had `per_minute` requests.
    fn admit(&self) -> bool {
        if self.per_minute == 0 {
            return true;
        }
        let now = Instant::now();
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        while recent
            .front()
            .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60))
        {
            recent.pop_front();
        }
        if recent.len() >= self.per_minute {
            return false;
        }
        recent.push_back(now);
        true
    }

    /// Is `host` reached only through its endpoint?
    pub fn bound(&self, host: &str) -> bool {
        self.list.iter().any(|b| b.host == host)
    }

    fn find(&self, name: &str) -> Option<&Binding> {
        self.list.iter().find(|b| b.name == name)
    }
}

fn tls_config() -> Result<ClientConfig, String> {
    let found = rustls_native_certs::load_native_certs();
    let mut roots = RootCertStore::empty();
    let (added, _) = roots.add_parsable_certificates(found.certs);
    if added == 0 {
        return Err(
            "no system certificate authorities found (is ca-certificates installed?)".into(),
        );
    }
    // Deprecated for lacking post-quantum key exchange; chosen for a simple build.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// Gives back its reservation of buffered bytes when dropped.
struct Reserved<'a>(&'a AtomicUsize, usize);

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::SeqCst);
    }
}

fn refuse(code: u16, why: impl Into<String>) -> Refusal {
    let reason = match code {
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        411 => "Length Required",
        429 => "Too Many Requests",
        413 => "Content Too Large",
        503 => "Service Unavailable",
        _ => "Bad Gateway",
    };
    (code, reason, why.into())
}

/// What the endpoint did, for the log; or a refusal not yet answered.
pub enum Outcome {
    Done(String),
    Refused(Refusal),
}

/// Serves one endpoint request; `first` holds body bytes already read with the head.
pub fn handle(
    guest: &mut UnixStream,
    first: Vec<u8>,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    bindings: &Bindings,
    upstream: Option<&str>,
) -> Outcome {
    match serve(guest, first, method, path, headers, bindings, upstream) {
        Ok(done) => Outcome::Done(done),
        Err(r) => Outcome::Refused(r),
    }
}

fn serve(
    guest: &mut UnixStream,
    first: Vec<u8>,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    bindings: &Bindings,
    upstream: Option<&str>,
) -> Result<String, Refusal> {
    let (name, rest) = match path[1..].split_once('/') {
        Some((name, rest)) => (name, format!("/{rest}")),
        None => (&path[1..], "/".to_string()),
    };
    let b = bindings.find(name).ok_or_else(|| {
        refuse(
            404,
            format!("no credential endpoint {}", escape(name.as_bytes())),
        )
    })?;
    let request = build(b, method, &rest, headers)?;
    if !bindings.admit() {
        return Err(refuse(
            429,
            format!(
                "{} {method}: over {} requests a minute (credential-requests-per-minute)",
                b.name, bindings.per_minute
            ),
        ));
    }
    let shown = format!("{} {method} {}", b.name, escape(rest.as_bytes()));

    let length = request.length;
    if length > MAX_BODY {
        return Err(refuse(
            413,
            format!("{shown}: body over {}", size(MAX_BODY as u64)),
        ));
    }
    if bindings.buffered.fetch_add(length, Ordering::SeqCst) + length > MAX_BUFFERED {
        bindings.buffered.fetch_sub(length, Ordering::SeqCst);
        return Err(refuse(
            503,
            format!("{shown}: too many large requests at once"),
        ));
    }
    let _reserved = Reserved(&bindings.buffered, length);
    let body = read_body(guest, first, length).map_err(|e| refuse(400, format!("{shown}: {e}")))?;
    if let Some(why) = b.policy.check_body(&body) {
        return Err(refuse(403, format!("{shown}: {why}")));
    }

    let (line, tin, tout) = match upstream {
        Some(up) => through_outer(guest, up, b, method, path, &request.head, &body, &shown)?,
        None => {
            let tls = bindings.tls.as_ref().ok_or_else(|| refuse(502, "no TLS"))?;
            direct(guest, tls, b, method, &rest, &request.head, &body, &shown)?
        }
    };
    bindings.requests.fetch_add(1, Ordering::SeqCst);
    bindings.tokens_in.fetch_add(tin, Ordering::SeqCst);
    bindings.tokens_out.fetch_add(tout, Ordering::SeqCst);
    Ok(line)
}

struct Built {
    /// Header lines for the bound host, with the secret in place (no request line).
    head: String,
    length: usize,
}

const HOP: [&str; 8] = [
    "host",
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
    "accept-encoding",
    "expect",
];

/// Checks the guest's headers and makes the ones that go up.
fn build(
    b: &Binding,
    method: &str,
    rest: &str,
    headers: &[(String, String)],
) -> Result<Built, Refusal> {
    let shown = format!("{} {method} {}", b.name, escape(rest.as_bytes()));
    if rest.contains(&b.placeholder) {
        return Err(refuse(403, format!("{shown}: placeholder in the URL")));
    }
    if !b.policy.allows(method, rest) {
        return Err(refuse(
            403,
            format!("{shown}: not a request this endpoint allows"),
        ));
    }
    let mut head = String::new();
    let mut length: Option<usize> = None;
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if lower == b.header {
            if !is_placeholder(value, &b.scheme, &b.placeholder) {
                return Err(refuse(
                    403,
                    format!(
                        "{shown}: {name} holds another credential; only the placeholder is accepted"
                    ),
                ));
            }
            head.push_str(&format!("{name}: {}{}\r\n", b.scheme, b.secret));
            continue;
        }
        if b.refuse_headers.contains(&lower) {
            return Err(refuse(
                403,
                format!("{shown}: {name} is a credential header; not accepted"),
            ));
        }
        if value.contains(&b.placeholder) {
            return Err(refuse(
                403,
                format!("{shown}: placeholder in header {name}"),
            ));
        }
        if lower == "transfer-encoding" {
            return Err(refuse(
                411,
                format!("{shown}: send the body with a Content-Length"),
            ));
        }
        if lower == "content-length" {
            let n = value
                .parse::<usize>()
                .ok()
                .filter(|_| value.bytes().all(|c| c.is_ascii_digit()))
                .ok_or_else(|| refuse(400, format!("{shown}: malformed Content-Length")))?;
            if length.is_some_and(|l| l != n) {
                return Err(refuse(400, format!("{shown}: two Content-Lengths")));
            }
            length = Some(n);
            continue;
        }
        if HOP.contains(&lower.as_str()) || lower.starts_with("proxy-") {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(n) = length {
        head.push_str(&format!("Content-Length: {n}\r\n"));
    }
    // Uncompressed, so the secret can be found in responses.
    head.push_str("Accept-Encoding: identity\r\nConnection: close\r\n\r\n");
    Ok(Built {
        head,
        length: length.unwrap_or(0),
    })
}

fn is_placeholder(value: &str, scheme: &str, placeholder: &str) -> bool {
    value.len() == scheme.len() + placeholder.len()
        && value
            .get(..scheme.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
        && value.get(scheme.len()..) == Some(placeholder)
}

fn read_body(guest: &mut UnixStream, mut body: Vec<u8>, length: usize) -> Result<Vec<u8>, String> {
    if body.len() > length {
        return Err("more bytes than the Content-Length (one request per connection)".into());
    }
    let start = body.len();
    body.resize(length, 0);
    let _ = guest.set_read_timeout(Some(HEAD_TIMEOUT));
    guest
        .read_exact(&mut body[start..])
        .map_err(|e| format!("reading the body: {e}"))?;
    let _ = guest.set_read_timeout(None);
    Ok(body)
}

/// Sends the request to the bound host over TLS and streams the answer back, without the
/// secret.
#[allow(clippy::too_many_arguments)]
fn direct(
    guest: &mut UnixStream,
    tls: &Arc<ClientConfig>,
    b: &Binding,
    method: &str,
    target: &str,
    head: &str,
    body: &[u8],
    shown: &str,
) -> Result<(String, u64, u64), Refusal> {
    let (tcp, addr): (TcpStream, SocketAddr) =
        open(&b.host, 443).map_err(|(c, r, e)| (c, r, format!("{shown}: {}: {e}", b.host)))?;
    let _ = tcp.set_read_timeout(Some(RESPONSE_TIMEOUT));
    let _ = tcp.set_write_timeout(Some(RESPONSE_TIMEOUT));
    let server_name = ServerName::try_from(b.host.clone())
        .map_err(|_| refuse(502, format!("{shown}: bad host name")))?;
    let conn = ClientConnection::new(Arc::clone(tls), server_name)
        .map_err(|e| refuse(502, format!("{shown}: TLS: {e}")))?;
    let mut server = StreamOwned::new(conn, tcp);
    let line = format!("{method} {target} HTTP/1.1\r\nHost: {}\r\n", b.host);
    let sent = server
        .write_all(line.as_bytes())
        .and_then(|()| server.write_all(head.as_bytes()))
        .and_then(|()| server.write_all(body))
        .and_then(|()| server.flush());
    if let Err(e) = sent {
        return Err(refuse(502, format!("{shown}: {}: {e}", b.host)));
    }
    let up = (line.len() + head.len() + body.len()) as u64;
    let a = answer(&mut BufReader::new(server), &mut *guest, b, method)
        .map_err(|(c, r, e)| (c, r, format!("{shown}: {e}")))?;
    let note = match a.removed {
        0 => String::new(),
        n => format!("; removed the secret from the answer {n} times"),
    };
    let cut = if a.cut { "; cut short" } else { "" };
    let used = if a.tin + a.tout > 0 {
        format!(", {} tokens in, {} out", tokens(a.tin), tokens(a.tout))
    } else {
        String::new()
    };
    Ok((
        format!(
            "{shown} ({addr}): {} up, {} down, {}{used}{cut}{note}",
            size(up),
            size(a.down),
            a.status
        ),
        a.tin,
        a.tout,
    ))
}

struct Answered {
    status: u16,
    down: u64,
    tin: u64,
    tout: u64,
    cut: bool,
    removed: usize,
}

/// Reads the server's answer and passes it to the guest, without the secret.
fn answer(
    server: &mut impl BufRead,
    guest: impl Write,
    b: &Binding,
    method: &str,
) -> Result<Answered, Refusal> {
    let reply = read_reply_head(server).map_err(|e| refuse(502, format!("{}: {e}", b.host)))?;
    if let Some(enc) = reply
        .encoding
        .as_deref()
        .filter(|e| !e.eq_ignore_ascii_case("identity"))
    {
        return Err(refuse(
            502,
            format!(
                "answer compressed ({}), so it can't be checked",
                escape(enc.as_bytes())
            ),
        ));
    }
    let no_body =
        method == "HEAD" || reply.status / 100 == 1 || reply.status == 204 || reply.status == 304;

    let mut out = Redact::new(guest, b.secret.as_bytes(), b.placeholder.as_bytes());
    let mut head = format!("{}\r\n", reply.line);
    for (name, value) in &reply.headers {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "connection" | "keep-alive" | "transfer-encoding" | "content-length"
        ) {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if no_body {
        head.push_str("Content-Length: 0\r\n");
    }
    // The body ends when the connection closes.
    head.push_str("Connection: close\r\n\r\n");
    let ok = out
        .feed(head.as_bytes())
        .and_then(|()| match (no_body, reply.chunked, reply.length) {
            (true, _, _) => Ok(()),
            (_, true, _) => copy_chunked(server, &mut out),
            (_, _, Some(n)) => copy_some(server, &mut out, Some(n)),
            _ => copy_some(server, &mut out, None),
        })
        .and_then(|()| out.finish());
    let (tin, tout) = out.usage.totals();
    Ok(Answered {
        status: reply.status,
        down: out.total,
        tin,
        tout,
        cut: ok.is_err(),
        removed: out.removed,
    })
}

/// Inside a Lazaret guest: the request goes, placeholder and all, to the outer machine's
/// endpoint, which checks it again and puts the real value in.
#[allow(clippy::too_many_arguments)]
fn through_outer(
    guest: &mut UnixStream,
    upstream: &str,
    b: &Binding,
    method: &str,
    path: &str,
    head: &str,
    body: &[u8],
    shown: &str,
) -> Result<(String, u64, u64), Refusal> {
    let up: SocketAddr = upstream
        .parse()
        .map_err(|_| refuse(502, format!("bad proxy {upstream}")))?;
    let mut server = TcpStream::connect_timeout(&up, CONNECT_TIMEOUT)
        .map_err(|e| refuse(502, format!("{shown}: outer gateway: {e}")))?;
    // Here the "secret" is the outer placeholder; the request carries it as it is.
    let line = format!("{method} {path} HTTP/1.1\r\nHost: {upstream}\r\n");
    server
        .write_all(line.as_bytes())
        .and_then(|()| server.write_all(head.as_bytes()))
        .and_then(|()| server.write_all(body))
        .map_err(|e| refuse(502, format!("{shown}: outer gateway: {e}")))?;
    let _ = server.set_read_timeout(Some(RESPONSE_TIMEOUT));
    let mut out = Redact::new(&mut *guest, b.secret.as_bytes(), b.placeholder.as_bytes());
    let mut server = BufReader::new(server);
    let ok = copy_some(&mut server, &mut out, None).and_then(|()| out.finish());
    let cut = if ok.is_err() { ", cut short" } else { "" };
    let (tin, tout) = out.usage.totals();
    Ok((
        format!(
            "{shown}: through the outer gateway, {} up, {} down{cut}",
            size((line.len() + head.len() + body.len()) as u64),
            size(out.total)
        ),
        tin,
        tout,
    ))
}

struct Reply {
    line: String,
    status: u16,
    headers: Vec<(String, String)>,
    chunked: bool,
    length: Option<u64>,
    encoding: Option<String>,
}

fn read_reply_head(r: &mut impl BufRead) -> io::Result<Reply> {
    let bad = |what: &str| io::Error::other(format!("malformed answer: {what}"));
    let mut total = 0;
    let line = read_line(r, &mut total)?;
    let mut parts = line.splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|_| version.starts_with("HTTP/1."))
        .ok_or_else(|| bad("status line"))?;
    let mut headers = Vec::new();
    let (mut chunked, mut length, mut encoding) = (false, None, None);
    loop {
        let l = read_line(r, &mut total)?;
        if l.is_empty() {
            break;
        }
        let (name, value) = l.split_once(':').ok_or_else(|| bad("header"))?;
        let (name, value) = (name.trim().to_string(), value.trim().to_string());
        match name.to_ascii_lowercase().as_str() {
            "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
            "content-length" => length = Some(value.parse::<u64>().map_err(|_| bad("length"))?),
            "content-encoding" => encoding = Some(value.clone()),
            _ => {}
        }
        headers.push((name, value));
    }
    Ok(Reply {
        line,
        status,
        headers,
        chunked,
        length,
        encoding,
    })
}

/// One CRLF-ended line, without the CRLF; printable ASCII and tabs only.
fn read_line(r: &mut impl BufRead, total: &mut usize) -> io::Result<String> {
    let mut line = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        r.read_exact(&mut byte)?;
        *total += 1;
        if *total > MAX_HEAD {
            return Err(io::Error::other("answer head too long"));
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
    }
    if line.pop() != Some(b'\r') {
        return Err(io::Error::other("malformed line ending"));
    }
    if line
        .iter()
        .any(|&c| !(c == b'\t' || (0x20..0x7f).contains(&c)))
    {
        return Err(io::Error::other("control characters in the answer head"));
    }
    Ok(String::from_utf8(line).unwrap_or_default())
}

/// Copies `limit` bytes, or until the end.
fn copy_some(
    r: &mut impl BufRead,
    out: &mut Redact<impl Write>,
    limit: Option<u64>,
) -> io::Result<()> {
    let mut left = limit.unwrap_or(u64::MAX);
    while left > 0 {
        let buf = match r.fill_buf() {
            Ok(b) => b,
            // Servers often close TLS without saying so; for a length-less body that is its end.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && limit.is_none() => return Ok(()),
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return match limit {
                None => Ok(()),
                Some(_) => Err(io::Error::other("answer ended early")),
            };
        }
        let n = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        out.feed(&buf[..n])?;
        r.consume(n);
        left -= n as u64;
    }
    Ok(())
}

/// Copies a chunked body, decoded.
fn copy_chunked(r: &mut impl BufRead, out: &mut Redact<impl Write>) -> io::Result<()> {
    loop {
        let mut total = 0;
        let line = read_line(r, &mut total)?;
        let hex = line.split(';').next().unwrap_or_default().trim();
        let n = u64::from_str_radix(hex, 16).map_err(|_| io::Error::other("malformed chunk"))?;
        if n == 0 {
            // Trailers, then the empty line.
            while !read_line(r, &mut total)?.is_empty() {}
            return Ok(());
        }
        copy_some(r, out, Some(n))?;
        if !read_line(r, &mut total)?.is_empty() {
            return Err(io::Error::other("malformed chunk end"));
        }
    }
}

/// Writes through, with `secret` replaced by `placeholder`. Only a tail that could be the
/// start of the secret is held back, so streamed answers aren't delayed.
struct Redact<'a, W: Write> {
    out: W,
    secret: &'a [u8],
    placeholder: &'a [u8],
    held: Vec<u8>,
    total: u64,
    removed: usize,
    usage: Usage,
}

impl<'a, W: Write> Redact<'a, W> {
    fn new(out: W, secret: &'a [u8], placeholder: &'a [u8]) -> Self {
        Redact {
            out,
            secret,
            placeholder,
            held: Vec::new(),
            total: 0,
            removed: 0,
            usage: Usage::default(),
        }
    }

    fn feed(&mut self, data: &[u8]) -> io::Result<()> {
        self.held.extend_from_slice(data);
        let (mut buf, n) = replace_all(&self.held, self.secret, self.placeholder);
        self.removed += n;
        let keep = (1..self.secret.len().min(buf.len() + 1))
            .rev()
            .find(|&k| buf.ends_with(&self.secret[..k]))
            .unwrap_or(0);
        self.held = buf.split_off(buf.len() - keep);
        self.send(&buf)
    }

    fn finish(&mut self) -> io::Result<()> {
        let held = std::mem::take(&mut self.held);
        self.send(&held)
    }

    fn send(&mut self, buf: &[u8]) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        self.out.write_all(buf)?;
        self.total += buf.len() as u64;
        self.usage.scan(buf);
        Ok(())
    }
}

/// Token counts in an answer, for the log: the largest of each count, since a stream
/// repeats them as they grow. Input includes cache reads and writes.
#[derive(Default)]
struct Usage {
    tail: Vec<u8>,
    counts: [u64; 4],
}

const USAGE_KEYS: [&[u8]; 4] = [
    b"\"input_tokens\":",
    b"\"cache_creation_input_tokens\":",
    b"\"cache_read_input_tokens\":",
    b"\"output_tokens\":",
];

impl Usage {
    fn scan(&mut self, data: &[u8]) {
        let mut w = std::mem::take(&mut self.tail);
        w.extend_from_slice(data);
        for (key, count) in USAGE_KEYS.iter().zip(self.counts.iter_mut()) {
            let mut from = 0;
            while let Some(i) = w[from..].windows(key.len()).position(|k| k == *key) {
                let start = from + i + key.len();
                let digits = w[start..]
                    .iter()
                    .skip_while(|c| **c == b' ')
                    .take_while(|c| c.is_ascii_digit())
                    .count();
                let skipped = w[start..].iter().take_while(|c| **c == b' ').count();
                let end = start + skipped + digits;
                // A number at the very end may go on in the next piece.
                if digits > 0 && end < w.len() {
                    let n = std::str::from_utf8(&w[start + skipped..end])
                        .ok()
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    *count = (*count).max(n);
                }
                from = start;
            }
        }
        let keep = w.len().saturating_sub(64);
        self.tail = w.split_off(keep);
    }

    fn totals(&self) -> (u64, u64) {
        (
            self.counts[0] + self.counts[1] + self.counts[2],
            self.counts[3],
        )
    }
}

fn tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// `hay` with every `from` replaced by `to`, and how many there were.
fn replace_all(hay: &[u8], from: &[u8], to: &[u8]) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(hay.len());
    let (mut i, mut n) = (0, 0);
    while i < hay.len() {
        if !from.is_empty() && hay[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
            n += 1;
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    (out, n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding() -> Binding {
        Binding {
            name: "claude-code".into(),
            host: "api.anthropic.com".into(),
            header: "authorization".into(),
            scheme: "Bearer ".into(),
            placeholder: "lazaret-anthropic-placeholder".into(),
            secret: "sk-REAL-123".into(),
            refuse_headers: vec!["x-api-key".into()],
            policy: Policy {
                paths: vec![
                    "GET /v1/models".into(),
                    "POST /v1/m".into(),
                    "POST /v1/messages".into(),
                ],
                ..Policy::default()
            },
        }
    }

    fn h(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn the_secret_goes_only_in_its_header() {
        let b = binding();
        let built = build(
            &b,
            "POST",
            "/v1/messages?beta=true",
            &h(&[
                ("Authorization", "bearer lazaret-anthropic-placeholder"),
                ("Content-Length", "12"),
                ("Accept-Encoding", "gzip"),
                ("Connection", "keep-alive"),
                ("anthropic-beta", "x,y"),
            ]),
        )
        .unwrap();
        assert_eq!(built.length, 12);
        assert!(built.head.contains("Authorization: Bearer sk-REAL-123\r\n"));
        assert!(built.head.contains("anthropic-beta: x,y\r\n"));
        assert!(built.head.contains("Accept-Encoding: identity\r\n"));
        assert!(!built.head.contains("gzip") && !built.head.contains("keep-alive"));
    }

    #[test]
    fn refusals() {
        let b = binding();
        let code =
            |path: &str, hs: &[(&str, &str)]| build(&b, "POST", path, &h(hs)).err().map(|r| r.0);
        // The guest's own key, in the bound header or another credential header.
        assert_eq!(
            code("/v1/m", &[("Authorization", "Bearer sk-own")]),
            Some(403)
        );
        assert_eq!(
            code(
                "/v1/m",
                &[("Authorization", "lazaret-anthropic-placeholder")]
            ),
            Some(403)
        );
        // As long as "Bearer placeholder", but another key or another scheme.
        let own = format!("Bearer {}", "x".repeat(29));
        assert_eq!(code("/v1/m", &[("Authorization", &own)]), Some(403));
        assert_eq!(
            code(
                "/v1/m",
                &[("Authorization", "Basic  lazaret-anthropic-placeholder")]
            ),
            Some(403)
        );
        assert_eq!(code("/v1/m", &[("x-api-key", "sk-own")]), Some(403));
        // The placeholder where the server could echo it back.
        assert_eq!(
            code(
                "/v1/m",
                &[("anthropic-beta", "lazaret-anthropic-placeholder")]
            ),
            Some(403)
        );
        assert_eq!(
            code("/v1/m?k=lazaret-anthropic-placeholder", &[]),
            Some(403)
        );
        assert_eq!(
            code("/v1/m", &[("Transfer-Encoding", "chunked")]),
            Some(411)
        );
        assert_eq!(code("/v1/m", &[("Content-Length", "+5")]), Some(400));
        assert_eq!(
            code("/v1/m", &[("Content-Length", "5"), ("content-length", "6")]),
            Some(400)
        );
        assert_eq!(code("/v1/m", &[]), None);
        assert_eq!(code("/v1/files", &[]), Some(403));
        // A path that leaves the allowed ones once the server resolves it.
        assert_eq!(code("/v1/m/../../v1/files", &[]), Some(403));
        assert_eq!(code("/v1/m/%2e%2e/files", &[]), Some(403));
    }

    #[test]
    fn placeholder_in_the_body_is_just_text() {
        use std::net::TcpListener;
        let outer = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = outer.local_addr().unwrap().to_string();
        let body = br#"{"text":"the guest gets lazaret-anthropic-placeholder"}"#;
        let seen = std::thread::spawn(move || {
            let (mut s, _) = outer.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0; 4096];
            while !got.ends_with(b"}") {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0);
                got.extend_from_slice(&buf[..n]);
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
            got
        });
        let bindings = Bindings::new(vec![binding()], true, 0).unwrap();
        let (mut guest, _other) = UnixStream::pair().unwrap();
        let headers = h(&[
            ("Authorization", "Bearer lazaret-anthropic-placeholder"),
            ("Content-Length", &body.len().to_string()),
        ]);
        let done = serve(
            &mut guest,
            body.to_vec(),
            "POST",
            "/claude-code/v1/messages",
            &headers,
            &bindings,
            Some(&addr),
        );
        assert!(done.is_ok());
        assert_eq!(bindings.buffered.load(Ordering::SeqCst), 0);
        let got = String::from_utf8(seen.join().unwrap()).unwrap();
        assert!(got.ends_with(std::str::from_utf8(body).unwrap()), "{got}");
        assert!(got.contains("Bearer sk-REAL-123"), "{got}");
    }

    #[test]
    fn redaction_across_pieces() {
        let mut out = Vec::new();
        let mut r = Redact::new(&mut out, b"SECRET", b"<p>");
        for piece in [&b"a SEC"[..], b"RET b SECR", b"ET", b" SE", b"x", b"SECRET"] {
            r.feed(piece).unwrap();
        }
        r.finish().unwrap();
        let removed = r.removed;
        assert_eq!(out, b"a <p> b <p> SEx<p>");
        assert_eq!(removed, 3);
    }

    #[test]
    fn redaction_of_short_pieces() {
        let mut out = Vec::new();
        let mut r = Redact::new(&mut out, b"SECRET", b"<p>");
        for piece in [&b"SECRE"[..], b"T", b" SE"] {
            r.feed(piece).unwrap();
        }
        // A possible start held at the end still goes out.
        r.finish().unwrap();
        assert_eq!(out, b"<p> SE");
    }

    #[test]
    fn redaction_holds_back_only_a_possible_start() {
        let mut out = Vec::new();
        let mut r = Redact::new(&mut out, b"SECRET", b"<p>");
        r.feed(b"data: hello\n\n").unwrap();
        assert_eq!(r.held, b"");
        r.feed(b"data: SE").unwrap();
        assert_eq!(r.held, b"SE");
    }

    #[test]
    fn usage_across_pieces() {
        let mut u = Usage::default();
        for piece in [
            &br#"data: {"usage":{"input_tokens":3,"cache_read_input_tok"#[..],
            br#"ens":12000,"output_tokens":1}}"#,
            br#"data: {"usage":{"output_tokens":12"#,
            br#"34}}"#,
        ] {
            u.scan(piece);
        }
        assert_eq!(u.totals(), (12003, 1234));
        assert_eq!(tokens(12003), "12.0k");
    }

    #[test]
    fn bound_hosts() {
        let b = Bindings::new(vec![binding()], true, 0).unwrap();
        assert!(b.bound("api.anthropic.com"));
        assert!(!b.bound("anthropic.com") && !b.bound("claude-code"));
    }

    #[test]
    fn one_request_per_connection() {
        let bindings = Bindings::new(vec![binding()], true, 0).unwrap();
        let (mut guest, _other) = UnixStream::pair().unwrap();
        let headers = h(&[
            ("Authorization", "Bearer lazaret-anthropic-placeholder"),
            ("Content-Length", "2"),
        ]);
        let done = serve(
            &mut guest,
            b"{}GET /next".to_vec(),
            "POST",
            "/claude-code/v1/messages",
            &headers,
            &bindings,
            Some("127.0.0.1:1"),
        );
        assert_eq!(done.err().map(|r| r.0), Some(400));
        assert_eq!(bindings.buffered.load(Ordering::SeqCst), 0);
    }

    fn answered(reply: &[u8], method: &str) -> (Result<Answered, Refusal>, String) {
        let mut out = Vec::new();
        let a = answer(&mut &reply[..], &mut out, &binding(), method);
        (a, String::from_utf8(out).unwrap())
    }

    #[test]
    fn answers() {
        // The secret is removed, and nothing past the length is passed on.
        let (a, out) = answered(
            b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: keep-alive\r\n\r\nkey sk-REAL-123next",
            "POST",
        );
        let a = a.unwrap();
        assert_eq!(
            out,
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nkey lazaret-anthropic-placeholder"
        );
        assert_eq!(
            (a.status, a.down, a.removed, a.cut),
            (200, out.len() as u64, 1, false)
        );
        // Chunked, decoded.
        let (a, out) = answered(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nab \r\n0\r\n\r\n",
            "POST",
        );
        assert!(!a.unwrap().cut);
        assert_eq!(out, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nab ");
        // No length: up to the end.
        let (a, out) = answered(b"HTTP/1.1 200 OK\r\n\r\nall of it", "POST");
        assert!(!a.unwrap().cut && out.ends_with("\r\n\r\nall of it"));
        // Shorter than its length.
        let (a, _) = answered(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort", "POST");
        assert!(a.unwrap().cut);
        // No body, whatever the server says.
        for (reply, method) in [
            (&b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n"[..], "HEAD"),
            (b"HTTP/1.1 103 Early Hints\r\n\r\nbody", "POST"),
            (b"HTTP/1.1 204 No Content\r\n\r\nbody", "POST"),
            (b"HTTP/1.1 304 Not Modified\r\n\r\nbody", "GET"),
        ] {
            let (a, out) = answered(reply, method);
            assert!(!a.unwrap().cut);
            assert!(
                out.ends_with("Content-Length: 0\r\nConnection: close\r\n\r\n"),
                "{out}"
            );
        }
        // A compressed answer could hide the secret.
        let (a, out) = answered(
            b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\nxx",
            "POST",
        );
        assert_eq!(a.err().map(|r| r.0), Some(502));
        assert!(out.is_empty());
        let (a, _) = answered(
            b"HTTP/1.1 200 OK\r\nContent-Encoding: Identity\r\n\r\nxx",
            "POST",
        );
        assert!(a.is_ok());
    }

    struct Failing(io::ErrorKind);

    impl Read for Failing {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(self.0.into())
        }
    }

    #[test]
    fn body_ends() {
        let copy = |kind, limit| {
            let mut out = Vec::new();
            let mut r = Redact::new(&mut out, b"SECRET", b"<p>");
            copy_some(&mut BufReader::new(Failing(kind)), &mut r, limit).is_ok()
        };
        // A TLS close without notice ends a body with no length, and only that.
        assert!(copy(io::ErrorKind::UnexpectedEof, None));
        assert!(!copy(io::ErrorKind::UnexpectedEof, Some(5)));
        assert!(!copy(io::ErrorKind::ConnectionReset, None));
    }

    #[test]
    fn rate_cap() {
        let b = Bindings {
            per_minute: 2,
            ..Bindings::none()
        };
        assert!(b.admit() && b.admit() && !b.admit());
        assert!((0..100).all(|_| Bindings::none().admit()));
    }

    #[test]
    fn chunked_bodies() {
        let mut out = Vec::new();
        let mut r = Redact::new(&mut out, b"SECRET", b"<p>");
        let mut body = &b"4\r\nab S\r\n5;x=1\r\nECRET\r\n0\r\nTrailer: x\r\n\r\n"[..];
        copy_chunked(&mut body, &mut r).unwrap();
        r.finish().unwrap();
        assert_eq!(out, b"ab <p>");
        let mut r = Redact::new(Vec::new(), b"SECRET", b"<p>");
        assert!(copy_chunked(&mut &b"2\r\nabX\r\n0\r\n\r\n"[..], &mut r).is_err());
    }

    #[test]
    fn reply_heads() {
        let mut head = &b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\nrest"[..];
        let reply = read_reply_head(&mut head).unwrap();
        assert_eq!(reply.status, 200);
        assert!(reply.chunked);
        assert_eq!(head, b"rest");
        let mut bad = &b"HTTP/1.1 200 OK\r\nX: a\x1bb\r\n\r\n"[..];
        assert!(read_reply_head(&mut bad).is_err());
        let mut head =
            &b"HTTP/1.1 200 OK\r\ncontent-length: 12\r\nContent-Encoding: br\r\n\r\n"[..];
        let reply = read_reply_head(&mut head).unwrap();
        assert_eq!(reply.length, Some(12));
        assert_eq!(reply.encoding.as_deref(), Some("br"));
        assert!(!reply.chunked);
        // Large heads pass, up to the limit.
        let big = |n: usize| format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "a".repeat(n));
        assert!(read_reply_head(&mut big(8000).as_bytes()).is_ok());
        assert!(read_reply_head(&mut big(MAX_HEAD).as_bytes()).is_err());
    }
}
