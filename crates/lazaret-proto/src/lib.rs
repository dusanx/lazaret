//! Messages between host and guest, framed for a byte stream (vsock).
//!
//! A frame is 1 byte type, 4 bytes big-endian payload length, then the payload.
//! The host must treat everything it reads as hostile: lengths are checked before
//! anything is allocated, and fixed-size frames must have exactly their size.

use std::fmt;
use std::io::{self, Read, Write};

/// Guest vsock port for control messages (host to guest).
pub const CONTROL_PORT: u32 = 5000;
/// Guest vsock port for terminal sessions.
pub const TERMINAL_PORT: u32 = 5001;

/// Largest payload accepted or sent.
pub const MAX_PAYLOAD: usize = 64 * 1024;

const HEADER_LEN: usize = 5;

const TYPE_DATA: u8 = 1;
const TYPE_RESIZE: u8 = 2;
const TYPE_EXIT: u8 = 3;
const TYPE_SHUTDOWN: u8 = 4;
const TYPE_OPEN: u8 = 5;

/// Longest tmux session name accepted.
pub const MAX_SESSION_NAME: usize = 32;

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
        let (frame_type, payload) = match self {
            Frame::Data(bytes) => (TYPE_DATA, bytes.clone()),
            Frame::Resize { cols, rows } => {
                let mut p = cols.to_be_bytes().to_vec();
                p.extend_from_slice(&rows.to_be_bytes());
                (TYPE_RESIZE, p)
            }
            Frame::Exit(status) => (TYPE_EXIT, status.to_be_bytes().to_vec()),
            Frame::Shutdown => (TYPE_SHUTDOWN, Vec::new()),
            Frame::Open { cols, rows, tmux } => {
                let mut p = cols.to_be_bytes().to_vec();
                p.extend_from_slice(&rows.to_be_bytes());
                if let Some(name) = tmux {
                    if !valid_session_name(name) {
                        return Err(Error::BadSessionName);
                    }
                    p.extend_from_slice(name.as_bytes());
                }
                (TYPE_OPEN, p)
            }
        };
        if payload.len() > MAX_PAYLOAD {
            return Err(Error::TooLarge(payload.len()));
        }
        let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
        out.push(frame_type);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&payload);
        Ok(out)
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
    Frame::decode(frame_type, payload).map(Some)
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
        for (frame_type, len) in [(TYPE_RESIZE, 3), (TYPE_EXIT, 5), (TYPE_SHUTDOWN, 1)] {
            let mut bytes = vec![frame_type, 0, 0, 0, len as u8];
            bytes.extend(vec![0; len]);
            assert!(matches!(
                read_frame(&mut Cursor::new(bytes)),
                Err(Error::BadLength { .. })
            ));
        }
    }
}
