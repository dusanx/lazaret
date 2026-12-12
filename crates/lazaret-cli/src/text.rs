//! Showing guest-written text on the host terminal safely.

/// Like `cat -v`: newlines and tabs kept, CR dropped, other control bytes as ^X,
/// non-ASCII bytes as \xNN. Nothing in the result can drive the terminal.
pub fn escape_log(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len());
    for &b in bytes {
        match b {
            b'\n' | b'\t' | 0x20..=0x7e => s.push(char::from(b)),
            b'\r' => {}
            0x7f => s.push_str("^?"),
            0..=0x1f => {
                s.push('^');
                s.push(char::from(b + 0x40));
            }
            _ => s.push_str(&format!("\\x{b:02x}")),
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_escaping() {
        assert_eq!(escape_log(b"ok\r\n"), "ok\n");
        assert_eq!(escape_log(b"\x1b]52;c;x\x07"), "^[]52;c;x^G");
        assert_eq!(escape_log("é".as_bytes()), "\\xc3\\xa9");
        assert_eq!(escape_log(b"\x7f\t"), "^?\t");
    }
}
