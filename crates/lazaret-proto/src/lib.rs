//! Messages between host and guest, framed for a byte stream (vsock).
//!
//! A frame is 1 byte type, 4 bytes big-endian payload length, then the payload.
//! The host must treat everything it reads as hostile: lengths are checked before
//! anything is allocated, and fixed-size frames must have exactly their size.

use std::borrow::Cow;
use std::fmt;
use std::io::{self, Read, Write};

/// Guest vsock port for control messages (host to guest).
pub const CONTROL_PORT: u32 = 5000;
/// Guest vsock port for terminal sessions.
pub const TERMINAL_PORT: u32 = 5001;
/// Guest vsock port for folder sync (one connection per run, opened by the host).
pub const SYNC_PORT: u32 = 5002;
/// Guest vsock port for host connections to guest TCP ports; each starts with the 2-byte
/// big-endian TCP port.
pub const FORWARD_PORT: u32 = 5003;
/// Host vsock port of the network gateway (guest to host; an HTTP proxy connection each).
pub const GATEWAY_PORT: u32 = 6000;
/// The guest's proxy port, which leads to the host gateway.
pub const GUEST_PROXY: &str = "127.0.0.1:3128";
/// Written by lazaret-init once the guest proxy listens; tells programs they run in a guest.
pub const GUEST_MARKER: &str = "/run/lazaret/guest";

/// Largest payload accepted or sent.
pub const MAX_PAYLOAD: usize = 64 * 1024;

const HEADER_LEN: usize = 5;

const TYPE_DATA: u8 = 1;
const TYPE_RESIZE: u8 = 2;
const TYPE_EXIT: u8 = 3;
const TYPE_SHUTDOWN: u8 = 4;
const TYPE_OPEN: u8 = 5;
const TYPE_LIST_SESSIONS: u8 = 6;
const TYPE_SESSIONS: u8 = 7;
const TYPE_SETUP: u8 = 8;
const TYPE_SETUP_DONE: u8 = 9;
const TYPE_BOOT: u8 = 10;
const TYPE_BOOTED: u8 = 11;
const TYPE_TIME: u8 = 12;

/// Most items in one Setup, longest environment value and file content.
pub const MAX_SETUP_ITEMS: usize = 32;
const MAX_ENV_VALUE: usize = 4096;
const MAX_SETUP_FILE: usize = 16 * 1024;

/// Longest tmux session name accepted.
pub const MAX_SESSION_NAME: usize = 32;
/// Most tmux sessions reported by the guest.
pub const MAX_SESSIONS: usize = 256;

/// Session names: 1 to 32 of `A-Z a-z 0-9 _ -`.
pub fn valid_session_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SESSION_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// Terminal bytes, either direction.
    Data(Vec<u8>),
    /// Host to guest: the terminal size changed.
    Resize { cols: u16, rows: u16 },
    /// Guest to host: the session's shell exited with this status (128 + signal if killed).
    Exit(i32),
    /// Host to guest, control port: power off.
    Shutdown,
    /// Host to guest, first frame of a terminal session: initial size, and a tmux
    /// session to attach to (created if missing) instead of a plain login shell.
    Open {
        cols: u16,
        rows: u16,
        tmux: Option<String>,
    },
    /// Host to guest, control port: which tmux sessions exist?
    ListSessions,
    /// Guest to host, reply to ListSessions: session names, each valid.
    Sessions(Vec<String>),
    /// Host to guest, control port, once per boot: what credential binding needs inside.
    Setup(Vec<SetupItem>),
    /// Guest to host, reply to Setup.
    SetupDone,
    /// Host to guest, control port, once the machine is ready: run the user's boot script.
    Boot,
    /// Guest to host, reply to Boot: whether there was a script to start.
    Booted(bool),
    /// Host to guest, control port: the host's clock, nanoseconds since 1970. Sent at boot
    /// and after the host slept.
    Time(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupItem {
    /// Added to every session's environment.
    Env { name: String, value: String },
    /// /etc/DIR/FILE, on a tmpfs mounted over /etc/DIR for this boot only.
    EtcFile {
        dir: String,
        file: String,
        content: Vec<u8>,
    },
    /// ~/FILE in the user's home, written only if missing.
    HomeFile { file: String, content: Vec<u8> },
}

/// An environment variable name: a letter or '_', then letters, digits and '_'.
fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// One path segment: 1 to 64 of `A-Z a-z 0-9 . _ -`, not "." or "..", not starting with '-'.
fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s != "."
        && s != ".."
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

impl SetupItem {
    fn valid(&self) -> bool {
        match self {
            SetupItem::Env { name, value } => {
                valid_env_name(name) && value.len() <= MAX_ENV_VALUE && !value.contains('\0')
            }
            SetupItem::EtcFile { dir, file, content } => {
                valid_segment(dir)
                    && !dir.starts_with('.')
                    && valid_segment(file)
                    && content.len() <= MAX_SETUP_FILE
            }
            SetupItem::HomeFile { file, content } => {
                valid_segment(file) && content.len() <= MAX_SETUP_FILE
            }
        }
    }
}

fn put(p: &mut Vec<u8>, field: &[u8]) {
    p.extend_from_slice(&(field.len() as u32).to_be_bytes());
    p.extend_from_slice(field);
}

/// Reads length-prefixed fields from a payload.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (&b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(b)
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = u32::from_be_bytes(self.0.get(..4)?.try_into().ok()?) as usize;
        let field = self.0.get(4..4 + len)?;
        self.0 = &self.0[4 + len..];
        Some(field)
    }
    fn text(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }
}

fn decode_setup(payload: &[u8]) -> Option<Vec<SetupItem>> {
    let mut f = Fields(payload);
    let mut items = Vec::new();
    while !f.0.is_empty() {
        let item = match f.byte()? {
            1 => SetupItem::Env {
                name: f.text()?,
                value: f.text()?,
            },
            2 => SetupItem::EtcFile {
                dir: f.text()?,
                file: f.text()?,
                content: f.bytes()?.to_vec(),
            },
            3 => SetupItem::HomeFile {
                file: f.text()?,
                content: f.bytes()?.to_vec(),
            },
            _ => return None,
        };
        if !item.valid() || items.len() == MAX_SETUP_ITEMS {
            return None;
        }
        items.push(item);
    }
    Some(items)
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The stream ended in the middle of a frame.
    Truncated,
    TooLarge(usize),
    UnknownType(u8),
    BadLength {
        frame_type: u8,
        len: usize,
    },
    BadSessionName,
    TooManySessions(usize),
    BadSetup,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Truncated => write!(f, "stream ended inside a frame"),
            Error::TooLarge(len) => write!(f, "frame payload of {len} bytes exceeds {MAX_PAYLOAD}"),
            Error::UnknownType(t) => write!(f, "unknown frame type {t}"),
            Error::BadLength { frame_type, len } => {
                write!(f, "frame type {frame_type} with wrong length {len}")
            }
            Error::BadSessionName => write!(
                f,
                "session name must be 1 to {MAX_SESSION_NAME} of A-Z a-z 0-9 _ -"
            ),
            Error::TooManySessions(n) => write!(f, "{n} sessions; at most {MAX_SESSIONS}"),
            Error::BadSetup => write!(f, "malformed setup"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

impl Frame {
    /// The frame as bytes, header included.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let (frame_type, payload): (u8, Cow<[u8]>) = match self {
            Frame::Data(bytes) => (TYPE_DATA, Cow::Borrowed(bytes)),
            Frame::Resize { cols, rows } => {
                let mut p = cols.to_be_bytes().to_vec();
                p.extend_from_slice(&rows.to_be_bytes());
                (TYPE_RESIZE, p.into())
            }
            Frame::Exit(status) => (TYPE_EXIT, status.to_be_bytes().to_vec().into()),
            Frame::Shutdown => (TYPE_SHUTDOWN, Cow::Borrowed(&[])),
            Frame::ListSessions => (TYPE_LIST_SESSIONS, Cow::Borrowed(&[])),
            Frame::Sessions(names) => {
                if names.len() > MAX_SESSIONS {
                    return Err(Error::TooManySessions(names.len()));
                }
                if !names.iter().all(|n| valid_session_name(n)) {
                    return Err(Error::BadSessionName);
                }
                (TYPE_SESSIONS, names.join("\n").into_bytes().into())
            }
            Frame::Open { cols, rows, tmux } => {
                let mut p = cols.to_be_bytes().to_vec();
                p.extend_from_slice(&rows.to_be_bytes());
                if let Some(name) = tmux {
                    if !valid_session_name(name) {
                        return Err(Error::BadSessionName);
                    }
                    p.extend_from_slice(name.as_bytes());
                }
                (TYPE_OPEN, p.into())
            }
            Frame::Setup(items) => {
                if items.len() > MAX_SETUP_ITEMS || !items.iter().all(SetupItem::valid) {
                    return Err(Error::BadSetup);
                }
                let mut p = Vec::new();
                for item in items {
                    match item {
                        SetupItem::Env { name, value } => {
                            p.push(1);
                            put(&mut p, name.as_bytes());
                            put(&mut p, value.as_bytes());
                        }
                        SetupItem::EtcFile { dir, file, content } => {
                            p.push(2);
                            put(&mut p, dir.as_bytes());
                            put(&mut p, file.as_bytes());
                            put(&mut p, content);
                        }
                        SetupItem::HomeFile { file, content } => {
                            p.push(3);
                            put(&mut p, file.as_bytes());
                            put(&mut p, content);
                        }
                    }
                }
                (TYPE_SETUP, p.into())
            }
            Frame::SetupDone => (TYPE_SETUP_DONE, Cow::Borrowed(&[])),
            Frame::Boot => (TYPE_BOOT, Cow::Borrowed(&[])),
            Frame::Booted(started) => (TYPE_BOOTED, vec![u8::from(*started)].into()),
            Frame::Time(ns) => (TYPE_TIME, ns.to_be_bytes().to_vec().into()),
        };
        frame_bytes(frame_type, &payload)
    }

    fn decode(frame_type: u8, payload: Vec<u8>) -> Result<Frame, Error> {
        let bad_length = || Error::BadLength {
            frame_type,
            len: payload.len(),
        };
        match frame_type {
            TYPE_DATA => Ok(Frame::Data(payload)),
            TYPE_RESIZE => {
                let p: [u8; 4] = payload.as_slice().try_into().map_err(|_| bad_length())?;
                Ok(Frame::Resize {
                    cols: u16::from_be_bytes([p[0], p[1]]),
                    rows: u16::from_be_bytes([p[2], p[3]]),
                })
            }
            TYPE_EXIT => {
                let p: [u8; 4] = payload.as_slice().try_into().map_err(|_| bad_length())?;
                Ok(Frame::Exit(i32::from_be_bytes(p)))
            }
            TYPE_SHUTDOWN if payload.is_empty() => Ok(Frame::Shutdown),
            TYPE_SHUTDOWN => Err(bad_length()),
            TYPE_LIST_SESSIONS if payload.is_empty() => Ok(Frame::ListSessions),
            TYPE_LIST_SESSIONS => Err(bad_length()),
            TYPE_SESSIONS => {
                if payload.is_empty() {
                    return Ok(Frame::Sessions(Vec::new()));
                }
                let text = std::str::from_utf8(&payload).map_err(|_| Error::BadSessionName)?;
                let names: Vec<String> = text
                    .split('\n')
                    .take(MAX_SESSIONS + 1)
                    .map(str::to_string)
                    .collect();
                if names.len() > MAX_SESSIONS {
                    return Err(bad_length());
                }
                if !names.iter().all(|n| valid_session_name(n)) {
                    return Err(Error::BadSessionName);
                }
                Ok(Frame::Sessions(names))
            }
            TYPE_OPEN => {
                if payload.len() < 4 || payload.len() > 4 + MAX_SESSION_NAME {
                    return Err(bad_length());
                }
                let tmux = match std::str::from_utf8(&payload[4..]) {
                    Ok("") => None,
                    Ok(name) if valid_session_name(name) => Some(name.to_string()),
                    _ => return Err(Error::BadSessionName),
                };
                Ok(Frame::Open {
                    cols: u16::from_be_bytes([payload[0], payload[1]]),
                    rows: u16::from_be_bytes([payload[2], payload[3]]),
                    tmux,
                })
            }
            TYPE_SETUP => decode_setup(&payload)
                .map(Frame::Setup)
                .ok_or(Error::BadSetup),
            TYPE_SETUP_DONE if payload.is_empty() => Ok(Frame::SetupDone),
            TYPE_SETUP_DONE => Err(bad_length()),
            TYPE_BOOT if payload.is_empty() => Ok(Frame::Boot),
            TYPE_BOOT => Err(bad_length()),
            TYPE_BOOTED => match payload.as_slice() {
                [0] => Ok(Frame::Booted(false)),
                [1] => Ok(Frame::Booted(true)),
                _ => Err(bad_length()),
            },
            TYPE_TIME => {
                let p: [u8; 8] = payload.as_slice().try_into().map_err(|_| bad_length())?;
                Ok(Frame::Time(u64::from_be_bytes(p)))
            }
            other => Err(Error::UnknownType(other)),
        }
    }
}

/// Writes one frame.
pub fn write_frame(w: &mut impl Write, frame: &Frame) -> Result<(), Error> {
    w.write_all(&frame.encode()?)?;
    Ok(())
}

/// Reads one frame. Returns None if the stream ended cleanly between frames.
pub fn read_frame(r: &mut impl Read) -> Result<Option<Frame>, Error> {
    match read_raw(r)? {
        Some((frame_type, payload)) => Frame::decode(frame_type, payload).map(Some),
        None => Ok(None),
    }
}

/// Writes a frame of another message set (folder sync) with the same framing.
pub fn write_raw(w: &mut impl Write, frame_type: u8, payload: &[u8]) -> Result<(), Error> {
    w.write_all(&frame_bytes(frame_type, payload)?)?;
    Ok(())
}

fn frame_bytes(frame_type: u8, payload: &[u8]) -> Result<Vec<u8>, Error> {
    if payload.len() > MAX_PAYLOAD {
        return Err(Error::TooLarge(payload.len()));
    }
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.push(frame_type);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// Reads a frame's type and payload, length checked. None if the stream ended between frames.
pub fn read_raw(r: &mut impl Read) -> Result<Option<(u8, Vec<u8>)>, Error> {
    let mut header = [0u8; HEADER_LEN];
    match read_full(r, &mut header)? {
        0 => return Ok(None),
        HEADER_LEN => {}
        _ => return Err(Error::Truncated),
    }
    let frame_type = header[0];
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(Error::TooLarge(len));
    }
    let mut payload = vec![0u8; len];
    if read_full(r, &mut payload)? != len {
        return Err(Error::Truncated);
    }
    Ok(Some((frame_type, payload)))
}

/// Fills `buf` unless the stream ends first; returns how many bytes were read.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn roundtrip(frame: Frame) {
        let bytes = frame.encode().unwrap();
        let mut r = Cursor::new(bytes);
        assert_eq!(read_frame(&mut r).unwrap(), Some(frame));
        assert_eq!(read_frame(&mut r).unwrap(), None);
    }

    #[test]
    fn bad_setups() {
        let env = |name: &str, value: &str| SetupItem::Env {
            name: name.into(),
            value: value.into(),
        };
        let etc = |dir: &str, file: &str| SetupItem::EtcFile {
            dir: dir.into(),
            file: file.into(),
            content: Vec::new(),
        };
        for bad in [
            env("A=B", "x"),
            env("1A", "x"),
            env("", "x"),
            env("A", "x\0y"),
            etc("..", "x"),
            etc(".hidden", "x"),
            etc("a/b", "x"),
            etc("a", ".."),
            etc("a", "-x"),
            SetupItem::HomeFile {
                file: "a/b".into(),
                content: Vec::new(),
            },
            SetupItem::HomeFile {
                file: "x".into(),
                content: vec![0; MAX_SETUP_FILE + 1],
            },
        ] {
            assert!(Frame::Setup(vec![bad.clone()]).encode().is_err(), "{bad:?}");
        }
        // Decoding checks the same, so a hand-made frame can't get past.
        let mut p = vec![1];
        put(&mut p, b"A=B");
        put(&mut p, b"x");
        let bytes = frame_bytes(TYPE_SETUP, &p).unwrap();
        assert!(read_frame(&mut Cursor::new(bytes)).is_err());
        let bytes = frame_bytes(TYPE_SETUP, &[1, 0, 0, 0, 9, b'A']).unwrap();
        assert!(read_frame(&mut Cursor::new(bytes)).is_err());
    }

    #[test]
    fn roundtrips() {
        roundtrip(Frame::Data(b"hello\x1b[0m".to_vec()));
        roundtrip(Frame::Data(Vec::new()));
        roundtrip(Frame::Data(vec![7; MAX_PAYLOAD]));
        roundtrip(Frame::Resize {
            cols: 213,
            rows: 57,
        });
        roundtrip(Frame::Exit(0));
        roundtrip(Frame::Exit(-1));
        roundtrip(Frame::Shutdown);
        roundtrip(Frame::Open {
            cols: 80,
            rows: 24,
            tmux: None,
        });
        roundtrip(Frame::Open {
            cols: 1,
            rows: 2,
            tmux: Some("main".into()),
        });
        roundtrip(Frame::Open {
            cols: 1,
            rows: 2,
            tmux: Some("a".repeat(MAX_SESSION_NAME)),
        });
        roundtrip(Frame::ListSessions);
        roundtrip(Frame::Sessions(Vec::new()));
        roundtrip(Frame::SetupDone);
        roundtrip(Frame::Boot);
        roundtrip(Frame::Booted(false));
        roundtrip(Frame::Booted(true));
        roundtrip(Frame::Time(1_797_843_411_512_000_182));
        roundtrip(Frame::Setup(Vec::new()));
        roundtrip(Frame::Setup(vec![
            SetupItem::Env {
                name: "ANTHROPIC_BASE_URL".into(),
                value: "http://127.0.0.1:3128/claude-code".into(),
            },
            SetupItem::EtcFile {
                dir: "claude-code".into(),
                file: "managed-settings.json".into(),
                content: b"{}\n".to_vec(),
            },
            SetupItem::HomeFile {
                file: ".claude.json".into(),
                content: b"{}".to_vec(),
            },
        ]));
        roundtrip(Frame::Sessions(vec!["main".into(), "work-2".into()]));
    }

    #[test]
    fn hostile_session_lists_are_refused() {
        for payload in [
            &b"main\n"[..],
            b"\nmain",
            b"a b",
            b"main\n\x1b[31m",
            b"\xff",
        ] {
            let mut bytes = vec![TYPE_SESSIONS];
            bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            bytes.extend_from_slice(payload);
            assert!(read_frame(&mut bytes.as_slice()).is_err(), "{payload:?}");
        }
        let many = vec!["a"; MAX_SESSIONS + 1].join("\n");
        let mut bytes = vec![TYPE_SESSIONS];
        bytes.extend_from_slice(&(many.len() as u32).to_be_bytes());
        bytes.extend_from_slice(many.as_bytes());
        assert!(read_frame(&mut bytes.as_slice()).is_err());
    }

    #[test]
    fn session_names() {
        for good in ["main", "work-2", "a_b", "Z9"] {
            assert!(valid_session_name(good), "{good}");
        }
        let too_long = "a".repeat(MAX_SESSION_NAME + 1);
        for bad in [
            "",
            "a b",
            "a:b",
            "a.b",
            "-\n",
            "ä",
            "$(x)",
            too_long.as_str(),
        ] {
            assert!(!valid_session_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn open_refuses_bad_names_both_ways() {
        let frame = Frame::Open {
            cols: 1,
            rows: 1,
            tmux: Some("a;b".into()),
        };
        assert!(matches!(frame.encode(), Err(Error::BadSessionName)));
        let mut bytes = vec![TYPE_OPEN, 0, 0, 0, 7, 0, 1, 0, 1, b'a', b';', b'b'];
        assert!(matches!(
            read_frame(&mut Cursor::new(bytes.clone())),
            Err(Error::BadSessionName)
        ));
        bytes[4] = 4 + MAX_SESSION_NAME as u8 + 1;
        bytes.extend(vec![b'a'; MAX_SESSION_NAME]);
        assert!(matches!(
            read_frame(&mut Cursor::new(bytes)),
            Err(Error::BadLength { .. })
        ));
    }

    #[test]
    fn several_frames_in_one_stream() {
        let mut bytes = Frame::Data(b"a".to_vec()).encode().unwrap();
        bytes.extend(Frame::Exit(3).encode().unwrap());
        let mut r = Cursor::new(bytes);
        assert_eq!(
            read_frame(&mut r).unwrap(),
            Some(Frame::Data(b"a".to_vec()))
        );
        assert_eq!(read_frame(&mut r).unwrap(), Some(Frame::Exit(3)));
        assert_eq!(read_frame(&mut r).unwrap(), None);
    }

    #[test]
    fn refuses_to_encode_oversized_data() {
        assert!(matches!(
            Frame::Data(vec![0; MAX_PAYLOAD + 1]).encode(),
            Err(Error::TooLarge(_))
        ));
    }

    #[test]
    fn oversized_length_rejected_before_reading_payload() {
        let mut r = Cursor::new(vec![TYPE_DATA, 0xff, 0xff, 0xff, 0xff]);
        assert!(matches!(
            read_frame(&mut r),
            Err(Error::TooLarge(0xffff_ffff))
        ));
    }

    #[test]
    fn truncated_header() {
        let mut r = Cursor::new(vec![TYPE_DATA, 0, 0]);
        assert!(matches!(read_frame(&mut r), Err(Error::Truncated)));
    }

    #[test]
    fn truncated_payload() {
        let mut r = Cursor::new(vec![TYPE_DATA, 0, 0, 0, 4, b'a', b'b']);
        assert!(matches!(read_frame(&mut r), Err(Error::Truncated)));
    }

    #[test]
    fn unknown_type() {
        let mut r = Cursor::new(vec![99, 0, 0, 0, 0]);
        assert!(matches!(read_frame(&mut r), Err(Error::UnknownType(99))));
    }

    #[test]
    fn wrong_fixed_lengths() {
        for (frame_type, len) in [
            (TYPE_RESIZE, 3),
            (TYPE_EXIT, 5),
            (TYPE_SHUTDOWN, 1),
            (TYPE_TIME, 7),
        ] {
            let mut bytes = vec![frame_type, 0, 0, 0, len as u8];
            bytes.extend(vec![0; len]);
            assert!(matches!(
                read_frame(&mut Cursor::new(bytes)),
                Err(Error::BadLength { .. })
            ));
        }
    }
}
