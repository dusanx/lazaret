//! The name in a TLS ClientHello (SNI), read before a tunnel carries anything else, so a
//! tunnel opened for one name can't openly ask for another. Domain fronting (another Host
//! inside TLS) isn't stopped.

/// A ClientHello larger than this is refused.
pub const MAX_HELLO: usize = 64 << 10;

#[derive(Debug, PartialEq, Eq)]
pub enum Hello {
    /// The tunnel doesn't start with TLS.
    NotTls,
    /// A ClientHello, with the name it asks for, if any.
    Name(Option<String>),
    Bad(&'static str),
}

/// Reads the start of a tunnel; None until there are enough bytes to tell.
pub fn client_hello(buf: &[u8]) -> Option<Hello> {
    const HANDSHAKE: u8 = 22;
    match buf.first() {
        None => return None,
        Some(&HANDSHAKE) => {}
        Some(_) => return Some(Hello::NotTls),
    }
    // A ClientHello may be split over several records: join their contents.
    let mut hs = Vec::new();
    let mut pos = 0;
    loop {
        if hs.len() >= 4 {
            if hs[0] != 1 {
                return Some(Hello::Bad("TLS that doesn't start with a ClientHello"));
            }
            let total = 4 + be(&hs[1..4]);
            if total > MAX_HELLO {
                return Some(Hello::Bad("ClientHello too large"));
            }
            if hs.len() >= total {
                return Some(parse(&hs[4..total]).unwrap_or(Hello::Bad("malformed ClientHello")));
            }
        }
        let header = buf.get(pos..pos + 5)?;
        if header[0] != HANDSHAKE {
            return Some(Hello::Bad("malformed ClientHello"));
        }
        let len = be(&header[3..5]);
        let record = buf.get(pos + 5..pos + 5 + len)?;
        hs.extend_from_slice(record);
        pos += 5 + len;
    }
}

/// The ClientHello body: version, random, session id, ciphers, compression, extensions.
fn parse(b: &[u8]) -> Option<Hello> {
    let mut r = Reader(b);
    r.take(2 + 32)?;
    let n = r.num(1)?;
    r.take(n)?;
    let n = r.num(2)?;
    r.take(n)?;
    let n = r.num(1)?;
    r.take(n)?;
    if r.0.is_empty() {
        return Some(Hello::Name(None));
    }
    let n = r.num(2)?;
    let mut ext = Reader(r.take(n)?);
    let mut name = None;
    while !ext.0.is_empty() {
        let kind = ext.num(2)?;
        let n = ext.num(2)?;
        let data = ext.take(n)?;
        match kind {
            0 => name = Some(server_name(data)?),
            0xfe0d => return Some(Hello::Bad("encrypted ClientHello (ECH)")),
            _ => {}
        }
    }
    Some(Hello::Name(name))
}

/// The host name in a server_name extension, lowercased.
fn server_name(data: &[u8]) -> Option<String> {
    let mut r = Reader(data);
    let n = r.num(2)?;
    let mut list = Reader(r.take(n)?);
    while !list.0.is_empty() {
        let kind = list.num(1)?;
        let n = list.num(2)?;
        let name = list.take(n)?;
        if kind == 0 {
            let name = std::str::from_utf8(name).ok()?;
            return Some(name.to_ascii_lowercase());
        }
    }
    None
}

fn be(b: &[u8]) -> usize {
    b.iter().fold(0, |n, &x| n << 8 | usize::from(x))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }
    fn num(&mut self, bytes: usize) -> Option<usize> {
        self.take(bytes).map(be)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A minimal ClientHello in one record, with these extensions (type, data).
    pub fn hello(exts: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut body = vec![3, 3];
        body.extend([0; 32]);
        body.push(0); // session id
        body.extend([0, 2, 0x13, 0x01]); // one cipher
        body.extend([1, 0]); // null compression
        let mut ext = Vec::new();
        for (kind, data) in exts {
            ext.extend(kind.to_be_bytes());
            ext.extend((data.len() as u16).to_be_bytes());
            ext.extend(data);
        }
        body.extend((ext.len() as u16).to_be_bytes());
        body.extend(ext);
        let mut hs = vec![1];
        hs.extend(&(body.len() as u32).to_be_bytes()[1..]);
        hs.extend(body);
        let mut rec = vec![22, 3, 1];
        rec.extend((hs.len() as u16).to_be_bytes());
        rec.extend(hs);
        rec
    }

    pub fn sni(name: &str) -> (u16, Vec<u8>) {
        let mut entry = vec![0];
        entry.extend((name.len() as u16).to_be_bytes());
        entry.extend(name.as_bytes());
        let mut data = (entry.len() as u16).to_be_bytes().to_vec();
        data.extend(entry);
        (0, data)
    }

    #[test]
    fn names() {
        let h = hello(&[(10, vec![0, 2, 0, 29]), sni("Example.COM")]);
        assert_eq!(
            client_hello(&h),
            Some(Hello::Name(Some("example.com".into())))
        );
        assert_eq!(client_hello(&hello(&[])), Some(Hello::Name(None)));
        assert_eq!(client_hello(b"SSH-2.0-x"), Some(Hello::NotTls));
    }

    #[test]
    fn waits_for_the_whole_hello() {
        let h = hello(&[sni("example.com")]);
        for n in 0..h.len() {
            assert_eq!(client_hello(&h[..n]), None, "at {n}");
        }
    }

    #[test]
    fn split_over_records() {
        let h = hello(&[sni("example.com")]);
        let hs = &h[5..];
        let mut two = vec![22, 3, 1, 0, 10];
        two.extend(&hs[..10]);
        two.extend([22, 3, 1]);
        two.extend(((hs.len() - 10) as u16).to_be_bytes());
        two.extend(&hs[10..]);
        assert_eq!(
            client_hello(&two),
            Some(Hello::Name(Some("example.com".into())))
        );
    }

    #[test]
    fn refusals() {
        let ech = hello(&[sni("cloudflare-ech.com"), (0xfe0d, vec![0; 8])]);
        assert!(matches!(client_hello(&ech), Some(Hello::Bad(_))));
        let mut cut = hello(&[sni("example.com")]);
        cut[6] = 0xff; // handshake length beyond the limit
        assert!(matches!(client_hello(&cut), Some(Hello::Bad(_))));
        assert!(matches!(
            client_hello(&[22, 3, 1, 0, 4, 2, 0, 0, 0]),
            Some(Hello::Bad(_))
        ));
    }
}
