//! Sync messages. Framed like the other vsock messages (lazaret-proto); every field is
//! checked when read, and paths must pass path::valid.

use std::io::{Read, Write};

use lazaret_proto::{MAX_PAYLOAD, read_raw, write_raw};

use crate::path;
use crate::sig::Sig;

/// Largest data chunk of a file.
pub const CHUNK: usize = 60 * 1024;
pub const MAX_MAPS: usize = 64;
const MAX_TEXT: usize = 1024;
const MAX_TARGET: usize = 4095;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// Host: the maps of this run, by name, with their guest paths.
    Hello {
        maps: Vec<(String, Vec<u8>)>,
    },
    /// Guest: a map is set up (error None) or refused.
    MapState {
        map: u16,
        error: Option<String>,
    },
    Mkdir {
        map: u16,
        path: Vec<u8>,
    },
    Symlink {
        map: u16,
        path: Vec<u8>,
        base: Option<Sig>,
        target: Vec<u8>,
    },
    /// A file follows as Data chunks and FileEnd; the receiver hashes what arrives.
    FileStart {
        map: u16,
        path: Vec<u8>,
        base: Option<Sig>,
        exec: bool,
        mtime: (i64, u32),
    },
    Data(Vec<u8>),
    FileEnd,
    /// The sender could not read the file to the end; the receiver drops what it got.
    FileAbort,
    Remove {
        map: u16,
        path: Vec<u8>,
        base: Option<Sig>,
    },
    /// Host: the first copy of a map is complete.
    Ready {
        map: u16,
    },
    /// Guest: the first copy of a map is in place (error None), or could not be used.
    Mounted {
        map: u16,
        error: Option<String>,
    },
    /// Guest: everything up to here is sent; host replies Flushed once it is applied.
    Flush,
    Flushed,
}

#[derive(Debug)]
pub struct BadMsg(pub String);

fn bad<T>(what: &str) -> Result<T, BadMsg> {
    Err(BadMsg(what.into()))
}

struct Out(Vec<u8>);

impl Out {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn bytes(&mut self, v: &[u8]) {
        let n = u16::try_from(v.len()).expect("field fits in u16");
        self.u16(n);
        self.0.extend_from_slice(v);
    }
    /// Cut to MAX_TEXT on a character boundary, as the reader requires.
    fn text(&mut self, t: &str) {
        let mut end = t.len().min(MAX_TEXT);
        while !t.is_char_boundary(end) {
            end -= 1;
        }
        self.bytes(&t.as_bytes()[..end]);
    }
    fn sig(&mut self, s: &Option<Sig>) {
        match s {
            None => self.u8(0),
            Some(Sig::File { exec, size, hash }) => {
                self.u8(1);
                self.u8(*exec as u8);
                self.0.extend_from_slice(&size.to_be_bytes());
                self.0.extend_from_slice(hash);
            }
            Some(Sig::Link { hash }) => {
                self.u8(2);
                self.0.extend_from_slice(hash);
            }
            Some(Sig::Dir) => self.u8(3),
        }
    }
}

struct In<'a>(&'a [u8]);

impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], BadMsg> {
        if self.0.len() < n {
            return bad("message too short");
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, BadMsg> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, BadMsg> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn arr<const N: usize>(&mut self) -> Result<[u8; N], BadMsg> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }
    fn bytes(&mut self, max: usize) -> Result<Vec<u8>, BadMsg> {
        let n = self.u16()? as usize;
        if n > max {
            return bad("field too long");
        }
        Ok(self.take(n)?.to_vec())
    }
    fn path(&mut self) -> Result<Vec<u8>, BadMsg> {
        let p = self.bytes(path::MAX_PATH)?;
        if !path::valid(&p) {
            return bad("invalid path");
        }
        Ok(p)
    }
    fn text(&mut self) -> Result<String, BadMsg> {
        String::from_utf8(self.bytes(MAX_TEXT)?).or_else(|_| bad("text is not UTF-8"))
    }
    fn bool(&mut self) -> Result<bool, BadMsg> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => bad("invalid flag"),
        }
    }
    fn sig(&mut self) -> Result<Option<Sig>, BadMsg> {
        Ok(match self.u8()? {
            0 => None,
            1 => Some(Sig::File {
                exec: self.bool()?,
                size: u64::from_be_bytes(self.arr()?),
                hash: self.arr()?,
            }),
            2 => Some(Sig::Link { hash: self.arr()? }),
            3 => Some(Sig::Dir),
            _ => return bad("invalid kind"),
        })
    }
    fn end(&self) -> Result<(), BadMsg> {
        if self.0.is_empty() {
            Ok(())
        } else {
            bad("trailing bytes")
        }
    }
}

impl Msg {
    fn encode(&self) -> (u8, Vec<u8>) {
        let mut o = Out(Vec::new());
        let t = match self {
            Msg::Hello { maps } => {
                o.u16(maps.len() as u16);
                for (name, guest) in maps {
                    o.text(name);
                    o.bytes(guest);
                }
                1
            }
            Msg::MapState { map, error } => {
                o.u16(*map);
                o.text(error.as_deref().unwrap_or(""));
                2
            }
            Msg::Mkdir { map, path } => {
                o.u16(*map);
                o.bytes(path);
                3
            }
            Msg::Symlink {
                map,
                path,
                base,
                target,
            } => {
                o.u16(*map);
                o.bytes(path);
                o.sig(base);
                o.bytes(target);
                4
            }
            Msg::FileStart {
                map,
                path,
                base,
                exec,
                mtime,
            } => {
                o.u16(*map);
                o.bytes(path);
                o.sig(base);
                o.u8(*exec as u8);
                o.0.extend_from_slice(&mtime.0.to_be_bytes());
                o.0.extend_from_slice(&mtime.1.to_be_bytes());
                5
            }
            Msg::Data(d) => {
                o.0.extend_from_slice(d);
                6
            }
            Msg::FileEnd => 7,
            Msg::Remove { map, path, base } => {
                o.u16(*map);
                o.bytes(path);
                o.sig(base);
                8
            }
            Msg::Ready { map } => {
                o.u16(*map);
                9
            }
            Msg::Flush => 10,
            Msg::Flushed => 11,
            Msg::FileAbort => 12,
            Msg::Mounted { map, error } => {
                o.u16(*map);
                o.text(error.as_deref().unwrap_or(""));
                13
            }
        };
        (t, o.0)
    }

    fn decode(t: u8, payload: &[u8]) -> Result<Msg, BadMsg> {
        let mut i = In(payload);
        let m = match t {
            1 => {
                let n = i.u16()? as usize;
                if n > MAX_MAPS {
                    return bad("too many maps");
                }
                let mut maps = Vec::with_capacity(n);
                for _ in 0..n {
                    maps.push((i.text()?, i.bytes(path::MAX_PATH)?));
                }
                Msg::Hello { maps }
            }
            2 => {
                let map = i.u16()?;
                let e = i.text()?;
                Msg::MapState {
                    map,
                    error: (!e.is_empty()).then_some(e),
                }
            }
            3 => Msg::Mkdir {
                map: i.u16()?,
                path: i.path()?,
            },
            4 => {
                let (map, path, base) = (i.u16()?, i.path()?, i.sig()?);
                let target = i.bytes(MAX_TARGET)?;
                if target.is_empty() || target.contains(&0) {
                    return bad("invalid symlink target");
                }
                Msg::Symlink {
                    map,
                    path,
                    base,
                    target,
                }
            }
            5 => {
                let (map, path, base, exec) = (i.u16()?, i.path()?, i.sig()?, i.bool()?);
                let secs = i64::from_be_bytes(i.arr()?);
                let nsecs = u32::from_be_bytes(i.arr()?);
                if nsecs >= 1_000_000_000 {
                    return bad("invalid time");
                }
                Msg::FileStart {
                    map,
                    path,
                    base,
                    exec,
                    mtime: (secs, nsecs),
                }
            }
            6 => {
                if payload.len() > CHUNK {
                    return bad("chunk too large");
                }
                return Ok(Msg::Data(payload.to_vec()));
            }
            7 => Msg::FileEnd,
            8 => Msg::Remove {
                map: i.u16()?,
                path: i.path()?,
                base: i.sig()?,
            },
            9 => Msg::Ready { map: i.u16()? },
            10 => Msg::Flush,
            11 => Msg::Flushed,
            12 => Msg::FileAbort,
            13 => {
                let map = i.u16()?;
                let e = i.text()?;
                Msg::Mounted {
                    map,
                    error: (!e.is_empty()).then_some(e),
                }
            }
            _ => return bad("unknown message type"),
        };
        i.end()?;
        Ok(m)
    }
}

pub fn write(w: &mut impl Write, m: &Msg) -> Result<(), String> {
    let (t, payload) = m.encode();
    debug_assert!(payload.len() <= MAX_PAYLOAD);
    write_raw(w, t, &payload).map_err(|e| e.to_string())
}

/// Reads one message; None when the other side closed the connection.
pub fn read(r: &mut impl Read) -> Result<Option<Msg>, String> {
    match read_raw(r).map_err(|e| e.to_string())? {
        None => Ok(None),
        Some((t, payload)) => Msg::decode(t, &payload).map(Some).map_err(|e| e.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(m: Msg) {
        let mut buf = Vec::new();
        write(&mut buf, &m).unwrap();
        assert_eq!(read(&mut &buf[..]).unwrap(), Some(m));
    }

    #[test]
    fn roundtrips() {
        let f = Some(Sig::File {
            exec: true,
            size: 7,
            hash: [9; 16],
        });
        roundtrip(Msg::Hello {
            maps: vec![("p".into(), b"/home/user/p".to_vec())],
        });
        roundtrip(Msg::MapState {
            map: 1,
            error: None,
        });
        roundtrip(Msg::MapState {
            map: 1,
            error: Some("no".into()),
        });
        roundtrip(Msg::Mounted {
            map: 2,
            error: None,
        });
        roundtrip(Msg::Mounted {
            map: 2,
            error: Some("not empty".into()),
        });
        roundtrip(Msg::Mkdir {
            map: 0,
            path: b"a/b".to_vec(),
        });
        roundtrip(Msg::Symlink {
            map: 0,
            path: b"l".to_vec(),
            base: Some(Sig::Dir),
            target: b"/x".to_vec(),
        });
        roundtrip(Msg::FileStart {
            map: 2,
            path: b"f".to_vec(),
            base: f,
            exec: false,
            mtime: (-5, 9),
        });
        roundtrip(Msg::Data(vec![1; CHUNK]));
        roundtrip(Msg::Remove {
            map: 0,
            path: b"f".to_vec(),
            base: Some(Sig::Link { hash: [1; 16] }),
        });
        for m in [
            Msg::FileEnd,
            Msg::FileAbort,
            Msg::Ready { map: 3 },
            Msg::Flush,
            Msg::Flushed,
        ] {
            roundtrip(m);
        }
    }

    #[test]
    fn hostile_messages_are_refused() {
        let raw = |t: u8, p: &[u8]| {
            let mut buf = Vec::new();
            write_raw(&mut buf, t, p).unwrap();
            read(&mut &buf[..])
        };
        let mk = |path: &[u8]| {
            let mut p = vec![0, 0];
            p.extend_from_slice(&(path.len() as u16).to_be_bytes());
            p.extend_from_slice(path);
            p
        };
        assert!(raw(3, &mk(b"a/b")).is_ok());
        for p in [
            &b"../x"[..],
            b"/etc/passwd",
            b"a/../../x",
            b"",
            b"a//b",
            b"a\0",
        ] {
            assert!(raw(3, &mk(p)).is_err(), "{p:?}");
        }
        let mut long = mk(b"a");
        long.push(0);
        assert!(raw(3, &long).is_err(), "trailing bytes");
        assert!(raw(3, &[0, 0, 0, 9, b'a']).is_err(), "length past the end");
        assert!(raw(6, &vec![0; CHUNK + 1]).is_err());
        assert!(raw(99, &[]).is_err());
        let mut f = mk(b"f");
        f.extend_from_slice(&[0, 0]);
        f.extend_from_slice(&0i64.to_be_bytes());
        f.extend_from_slice(&2_000_000_000u32.to_be_bytes());
        assert!(raw(5, &f).is_err(), "nanoseconds out of range");
        let mut l = mk(b"l");
        l.extend_from_slice(&[0, 0, 0]);
        assert!(raw(4, &l).is_err(), "empty symlink target");
    }
}
