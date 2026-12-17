//! Parsing proxy requests from the guest, strictly: anything unusual is refused.

use std::net::{Ipv4Addr, Ipv6Addr};

/// Longest request head (request line and headers) accepted.
pub const MAX_HEAD: usize = 16 * 1024;
const MAX_HOST: usize = 253;

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    /// CONNECT host:port, a tunnel (usually TLS).
    Connect { host: String, port: u16 },
    /// A plain HTTP request; `head` is rewritten for the origin server. `body` is its length,
    /// None for a chunked body (refused: only one request may reach the server, so its end
    /// must be known).
    Http {
        host: String,
        port: u16,
        head: Vec<u8>,
        body: Option<u64>,
    },
    /// A request to the gateway itself (`/name/...`): a credential endpoint.
    Endpoint {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
    },
}

/// Parses a request head (everything before the empty line, without it).
pub fn parse(head: &[u8]) -> Result<Request, String> {
    let head = std::str::from_utf8(head).map_err(|_| "request is not UTF-8")?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let parts: Vec<&str> = request_line.split(' ').collect();
    let [method, target, version] = parts[..] else {
        return Err("malformed request line".into());
    };
    if method.is_empty() || !method.bytes().all(|c| c.is_ascii_uppercase()) {
        return Err("malformed method".into());
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err("unsupported HTTP version".into());
    }
    let mut headers = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err("malformed header".into());
        };
        let token = |c: u8| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c);
        if name.is_empty() || !name.bytes().all(token) {
            return Err("malformed header name".into());
        }
        if value.bytes().any(|c| c == b'\r' || c == b'\n' || c == 0) {
            return Err("malformed header value".into());
        }
        headers.push((name, value.trim()));
    }

    if target.starts_with('/') {
        if target.bytes().any(|c| c <= b' ' || c == 0x7f) {
            return Err("malformed path".into());
        }
        return Ok(Request::Endpoint {
            method: method.into(),
            path: target.into(),
            headers: headers
                .into_iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect(),
        });
    }
    if method == "CONNECT" {
        let (host, port) = host_port(target, None)?;
        return Ok(Request::Connect { host, port });
    }
    let (authority, path) = absolute_http_url(target)?;
    let (host, port) = host_port(authority, Some(80))?;

    let mut length: Option<u64> = None;
    let mut chunked = false;
    for (name, value) in &headers {
        if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            let n = (!value.is_empty()
                && value.len() <= 15
                && value.bytes().all(|c| c.is_ascii_digit()))
            .then(|| value.parse::<u64>().ok())
            .flatten();
            match (n, length) {
                (Some(n), None) => length = Some(n),
                _ => return Err("malformed or repeated Content-Length".into()),
            }
        }
    }

    // Origin-form request line; Host from the URL; one request per connection.
    let mut out = format!("{method} {path} {version}\r\nHost: {authority}\r\n");
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if lower == "host" || lower == "connection" || lower == "keep-alive" {
            continue;
        }
        if lower.starts_with("proxy-") {
            continue;
        }
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("Connection: close\r\n\r\n");
    Ok(Request::Http {
        host,
        port,
        head: out.into_bytes(),
        body: if chunked {
            None
        } else {
            Some(length.unwrap_or(0))
        },
    })
}

/// Splits `http://authority/path?query` into authority and origin-form path.
fn absolute_http_url(target: &str) -> Result<(&str, String), String> {
    let rest = match target.get(..7) {
        Some(scheme) if scheme.eq_ignore_ascii_case("http://") => &target[7..],
        _ => return Err("only http:// URLs (use CONNECT for https)".into()),
    };
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    if path.bytes().any(|c| c <= b' ' || c == 0x7f) {
        return Err("malformed path".into());
    }
    let path = match path.as_bytes().first() {
        None => "/".to_string(),
        Some(b'?') => format!("/{path}"),
        _ => path.to_string(),
    };
    Ok((authority, path))
}

/// Parses `host:port`, `[v6]:port`, or without the port when there is a default.
fn host_port(s: &str, default_port: Option<u16>) -> Result<(String, u16), String> {
    let (host, port) = if let Some(rest) = s.strip_prefix('[') {
        let (v6, after) = rest.split_once(']').ok_or("malformed IPv6 address")?;
        v6.parse::<Ipv6Addr>()
            .map_err(|_| "malformed IPv6 address")?;
        let port = match after {
            "" => None,
            a => Some(a.strip_prefix(':').ok_or("malformed IPv6 address")?),
        };
        (v6.to_string(), port)
    } else {
        match s.rsplit_once(':') {
            Some((host, port)) => (valid_host(host)?, Some(port)),
            None => (valid_host(s)?, None),
        }
    };
    let port = match (port, default_port) {
        (Some(p), _) => parse_port(p)?,
        (None, Some(p)) => p,
        (None, None) => return Err("missing port".into()),
    };
    Ok((host, port))
}

fn parse_port(s: &str) -> Result<u16, String> {
    if s.is_empty() || s.len() > 5 || !s.bytes().all(|c| c.is_ascii_digit()) {
        return Err("malformed port".into());
    }
    match s.parse::<u16>() {
        Ok(p) if p > 0 => Ok(p),
        _ => Err("malformed port".into()),
    }
}

/// A DNS name (ASCII letters, digits, '-' and '_' in labels) or an IPv4 address, lowercased.
fn valid_host(host: &str) -> Result<String, String> {
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if host.parse::<Ipv4Addr>().is_ok() {
        return Ok(host);
    }
    if !valid_name(&host) {
        return Err("malformed host name".into());
    }
    Ok(host)
}

/// A lowercase DNS name: ASCII letters, digits, '-' and '_' in labels.
pub fn valid_name(host: &str) -> bool {
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
    };
    !host.is_empty() && host.len() <= MAX_HOST && host.split('.').all(label_ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connect(target: &str) -> Result<(String, u16), String> {
        match parse(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}").as_bytes())? {
            Request::Connect { host, port } => Ok((host, port)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn connect_targets() {
        assert_eq!(connect("github.com:443"), Ok(("github.com".into(), 443)));
        assert_eq!(connect("GitHub.COM.:443"), Ok(("github.com".into(), 443)));
        assert_eq!(connect("1.2.3.4:22"), Ok(("1.2.3.4".into(), 22)));
        assert_eq!(connect("a.com:65535"), Ok(("a.com".into(), 65535)));
        assert_eq!(
            connect("[2001:db8::1]:443"),
            Ok(("2001:db8::1".into(), 443))
        );
        for bad in [
            "github.com",
            "github.com:0",
            "github.com:65536",
            "github.com:+443",
            "github.com:000443",
            "git\u{1b}hub.com:443",
            "gíthub.com:443",
            "-a.com:443",
            "a..com:443",
            "user@github.com:443",
            "[::1:443",
            ":443",
        ] {
            assert!(connect(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn plain_http_is_rewritten() {
        let req = b"GET http://deb.debian.org/debian/dists/trixie/InRelease HTTP/1.1\r\n\
            Host: evil.example\r\nUser-Agent: apt\r\nProxy-Authorization: x\r\n\
            Connection: keep-alive\r\nProxy-Connection: keep-alive";
        let Ok(Request::Http {
            host, port, head, ..
        }) = parse(req)
        else {
            panic!()
        };
        assert_eq!((host.as_str(), port), ("deb.debian.org", 80));
        assert_eq!(
            String::from_utf8(head).unwrap(),
            "GET /debian/dists/trixie/InRelease HTTP/1.1\r\nHost: deb.debian.org\r\n\
             User-Agent: apt\r\nConnection: close\r\n\r\n"
        );
    }

    #[test]
    fn plain_http_paths_and_ports() {
        let head = |t: &str| match parse(format!("GET {t} HTTP/1.1").as_bytes()) {
            Ok(Request::Http {
                host, port, head, ..
            }) => {
                let head = String::from_utf8(head).unwrap();
                Ok((host, port, head.lines().next().unwrap().to_string()))
            }
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e),
        };
        assert_eq!(
            head("http://example.com"),
            Ok(("example.com".into(), 80, "GET / HTTP/1.1".into()))
        );
        assert_eq!(
            head("http://example.com:8080?q=1"),
            Ok(("example.com".into(), 8080, "GET /?q=1 HTTP/1.1".into()))
        );
        assert!(head("https://example.com/").is_err());
        assert!(head("httpx//example.com/").is_err());
        assert!(head("http://a-b_c.example/").is_ok());
        assert!(head("http://user:pw@example.com/").is_err());
    }

    #[test]
    fn endpoint_requests() {
        let r =
            parse(b"POST /claude-code/v1/messages?beta=true HTTP/1.1\r\nAuthorization: Bearer x")
                .unwrap();
        assert_eq!(
            r,
            Request::Endpoint {
                method: "POST".into(),
                path: "/claude-code/v1/messages?beta=true".into(),
                headers: vec![("Authorization".into(), "Bearer x".into())],
            }
        );
        assert!(parse(b"GET /a\x01 HTTP/1.1").is_err());
        assert!(parse(b"GET /a\x7f HTTP/1.1").is_err());
    }

    #[test]
    fn malformed_requests() {
        for bad in [
            &b"GET http://a.com/ HTTP/2"[..],
            b"get http://a.com/ HTTP/1.1",
            b"GET  http://a.com/ HTTP/1.1",
            b"GET http://a.com/ HTTP/1.1\r\nBad Header: x",
            b"GET http://a.com/ HTTP/1.1\r\n folded: x",
            b"GET http://a.com/ HTTP/1.1\r\nX: a\nb",
            b"GET http://a.com/\x1b HTTP/1.1",
            b"GET http://[2606:4700::1111]junk/ HTTP/1.1",
            b"CONNECT [2606:4700::1111]x443 HTTP/1.1",
            b"\xff",
        ] {
            assert!(parse(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn plain_http_body_length() {
        let body = |hs: &str| match parse(format!("POST http://a.example/ HTTP/1.1{hs}").as_bytes())
        {
            Ok(Request::Http { body, .. }) => Ok(body),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e),
        };
        assert_eq!(body(""), Ok(Some(0)));
        assert_eq!(body("\r\nContent-Length: 12"), Ok(Some(12)));
        assert_eq!(body("\r\ncontent-length: 0"), Ok(Some(0)));
        assert_eq!(body("\r\nTransfer-Encoding: chunked"), Ok(None));
        assert_eq!(
            body("\r\nContent-Length: 5\r\nTransfer-Encoding: chunked"),
            Ok(None)
        );
        for bad in ["+5", "-1", "0x5", "", "1,1", "9999999999999999"] {
            assert!(
                body(&format!("\r\nContent-Length: {bad}")).is_err(),
                "{bad:?}"
            );
        }
        assert!(body("\r\nContent-Length: 5\r\nContent-Length: 5").is_err());
    }
}
