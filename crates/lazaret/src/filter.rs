//! Filters guest terminal output before it reaches the host terminal (I13).
//!
//! Allowlist: text, a few control characters, colours, cursor movement, erasing, scrolling
//! and the terminal modes tmux and shells need, and, if allowed, clipboard writes (OSC 52)
//! of plain text. Everything else is dropped: other OSC (clipboard reads, notifications,
//! links, titles), DCS, APC, PM, SOS, window operations, C1 controls.
//! Only complete, allowed sequences are written, so the host terminal is never left
//! inside a sequence or string the guest started.

use std::io::Write;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const DEL: u8 = 0x7f;
const REPLACEMENT: &[u8] = "\u{FFFD}".as_bytes();

/// Longest escape sequence kept; longer ones are dropped.
const MAX_SEQUENCE: usize = 64;
const MAX_PARAMS: usize = 32;
const MAX_PARAM_VALUE: u32 = 9999;
/// Largest clipboard text the guest may set.
const MAX_CLIPBOARD: usize = 1 << 20;
/// Its OSC 52 sequence: "52;c;" and the text in base64.
const MAX_OSC: usize = 16 + MAX_CLIPBOARD.div_ceil(3) * 4;

/// DEC private modes allowed with CSI ? h / l.
const PRIVATE_MODES: &[u32] = &[
    1,    // application cursor keys
    6,    // origin mode
    7,    // autowrap
    12,   // cursor blink
    25,   // cursor visible
    47,   // alternate screen
    1000, // mouse reporting
    1002, 1003, 1004, 1005, 1006, 1007, 1015, //
    1047, 1048, 1049, // alternate screen variants
    2004, // bracketed paste
    2026, // synchronized output
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Ground,
    /// Inside a UTF-8 character, with this many continuation bytes still to come.
    Utf8(u8),
    Esc,
    EscIntermediate,
    Csi,
    /// A CSI sequence that got too long: skipped up to its final byte.
    CsiTooLong,
    /// OSC, DCS, APC, PM or SOS string: skipped up to BEL or ST (ESC \).
    Str,
    StrEsc,
}

pub struct Filter {
    state: State,
    /// The pending sequence or character (for strings, only the start, for the log).
    buf: Vec<u8>,
    dropped: u64,
    log: Option<Box<dyn Write + Send>>,
    clipboard: bool,
    /// The whole OSC string while it may be a clipboard write; None otherwise.
    osc: Option<Vec<u8>>,
    clipboard_writes: u64,
}

impl Filter {
    /// `clipboard`: let the guest set (never read) the host clipboard.
    pub fn new(log: Option<Box<dyn Write + Send>>, clipboard: bool) -> Filter {
        Filter {
            state: State::Ground,
            buf: Vec::with_capacity(MAX_SEQUENCE),
            dropped: 0,
            log,
            clipboard,
            osc: None,
            clipboard_writes: 0,
        }
    }

    /// How many clipboard writes were let through.
    pub fn clipboard_writes(&self) -> u64 {
        self.clipboard_writes
    }

    /// How many sequences and control characters were dropped so far.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Filters `input` and appends what may pass to `out`. Sequences split across calls are
    /// held back until complete.
    pub fn push(&mut self, input: &[u8], out: &mut Vec<u8>) {
        for &b in input {
            self.byte(b, out);
        }
    }

    fn byte(&mut self, b: u8, out: &mut Vec<u8>) {
        match self.state {
            State::Ground => self.ground(b, out),
            State::Utf8(left) => {
                if b & 0xc0 == 0x80 {
                    self.buf.push(b);
                    if left == 1 {
                        self.finish_utf8(out);
                    } else {
                        self.state = State::Utf8(left - 1);
                    }
                } else {
                    self.buf.clear();
                    self.state = State::Ground;
                    out.extend_from_slice(REPLACEMENT);
                    self.ground(b, out);
                }
            }
            State::Esc => self.esc(b, out),
            State::EscIntermediate => self.esc_intermediate(b, out),
            State::Csi => self.csi(b, out),
            State::CsiTooLong => {
                if !self.interrupts_sequence(b, out) && (0x40..=0x7e).contains(&b) {
                    self.drop_sequence();
                }
            }
            State::Str => match b {
                BEL => self.finish_string(out),
                CAN | SUB => self.drop_sequence(),
                ESC => self.state = State::StrEsc,
                _ => {
                    self.keep_for_log(b);
                    if let Some(osc) = &mut self.osc {
                        if osc.len() < MAX_OSC {
                            osc.push(b);
                        } else {
                            self.osc = None;
                        }
                    }
                }
            },
            State::StrEsc => {
                if b == b'\\' {
                    self.finish_string(out);
                } else {
                    self.drop_sequence();
                    self.ground(ESC, out);
                    self.byte(b, out);
                }
            }
        }
    }

    fn ground(&mut self, b: u8, out: &mut Vec<u8>) {
        match b {
            ESC => self.start(State::Esc, b),
            0x20..=0x7e => out.push(b),
            BEL | 0x08..=0x0d => out.push(b),
            0x00..=0x1f | DEL => self.drop_byte(b),
            0xc2..=0xdf => self.start(State::Utf8(1), b),
            0xe0..=0xef => self.start(State::Utf8(2), b),
            0xf0..=0xf4 => self.start(State::Utf8(3), b),
            _ => out.extend_from_slice(REPLACEMENT),
        }
    }

    fn start(&mut self, state: State, b: u8) {
        self.buf.clear();
        self.buf.push(b);
        self.state = state;
    }

    fn finish_utf8(&mut self, out: &mut Vec<u8>) {
        match std::str::from_utf8(&self.buf) {
            // U+0080..U+009F are the C1 controls (U+009B is CSI to some terminals).
            Ok(s) if s.starts_with(|c| ('\u{80}'..='\u{9f}').contains(&c)) => {
                self.drop_sequence();
                return;
            }
            Ok(_) => out.extend_from_slice(&self.buf),
            Err(_) => out.extend_from_slice(REPLACEMENT),
        }
        self.buf.clear();
        self.state = State::Ground;
    }

    fn esc(&mut self, b: u8, out: &mut Vec<u8>) {
        if self.interrupts_sequence(b, out) {
            return;
        }
        self.buf.push(b);
        match b {
            b'[' => self.state = State::Csi,
            b']' | b'P' | b'_' | b'^' | b'X' => {
                self.osc = (b == b']' && self.clipboard).then(Vec::new);
                self.state = State::Str;
            }
            0x20..=0x2f => self.state = State::EscIntermediate,
            // Save/restore cursor, keypad modes, index, next line, tab set, reverse index, reset.
            b'7' | b'8' | b'=' | b'>' | b'D' | b'E' | b'H' | b'M' | b'c' => self.emit(out),
            _ => self.drop_sequence(),
        }
    }

    fn esc_intermediate(&mut self, b: u8, out: &mut Vec<u8>) {
        if self.interrupts_sequence(b, out) {
            return;
        }
        self.buf.push(b);
        match b {
            0x20..=0x2f if self.buf.len() < 4 => {}
            // Character set selection: ASCII or line drawing, for G0 and G1.
            b'0' | b'B' if matches!(self.buf[..], [ESC, b'(' | b')', _]) => self.emit(out),
            _ => self.drop_sequence(),
        }
    }

    fn csi(&mut self, b: u8, out: &mut Vec<u8>) {
        if self.interrupts_sequence(b, out) {
            return;
        }
        if (0x40..=0x7e).contains(&b) {
            self.buf.push(b);
            if csi_allowed(&self.buf[2..]) {
                self.emit(out);
            } else {
                self.drop_sequence();
            }
        } else if self.buf.len() >= MAX_SEQUENCE {
            self.state = State::CsiTooLong;
        } else {
            self.buf.push(b);
        }
    }

    /// Handles bytes that act the same way inside any escape sequence; true if `b` was one.
    fn interrupts_sequence(&mut self, b: u8, out: &mut Vec<u8>) -> bool {
        match b {
            ESC => {
                self.drop_sequence();
                self.start(State::Esc, b);
            }
            CAN | SUB => self.drop_sequence(),
            DEL => {}
            // Terminals run other control characters immediately, without ending the sequence.
            BEL | 0x08..=0x0d => out.push(b),
            0x00..=0x1f => self.drop_byte(b),
            0x80..=0xff => {
                self.drop_sequence();
                self.ground(b, out);
            }
            _ => return false,
        }
        true
    }

    fn emit(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.buf);
        self.buf.clear();
        self.state = State::Ground;
    }

    /// A string ended properly: a clipboard write passes (rewritten), anything else is dropped.
    fn finish_string(&mut self, out: &mut Vec<u8>) {
        let Some(data) = self.osc.take().and_then(clipboard_data) else {
            return self.drop_sequence();
        };
        out.extend_from_slice(b"\x1b]52;c;");
        out.extend_from_slice(&data);
        out.push(BEL);
        self.clipboard_writes += 1;
        self.buf.clear();
        self.state = State::Ground;
    }

    fn keep_for_log(&mut self, b: u8) {
        if self.buf.len() < MAX_SEQUENCE {
            self.buf.push(b);
        }
    }

    fn drop_sequence(&mut self) {
        self.osc = None;
        self.dropped += 1;
        if let Some(log) = &mut self.log {
            let _ = writeln!(log, "dropped {}", escape(&self.buf));
        }
        self.buf.clear();
        self.state = State::Ground;
    }

    fn drop_byte(&mut self, b: u8) {
        let pending = std::mem::replace(&mut self.buf, vec![b]);
        let state = self.state;
        self.drop_sequence();
        self.buf = pending;
        self.state = state;
    }
}

/// The base64 text of an OSC 52 clipboard write (after "ESC ]"), if it is one and safe:
/// never a read ("?"), and only text without control characters other than tab and newline,
/// so nothing pasted later can act on a terminal by itself.
fn clipboard_data(osc: Vec<u8>) -> Option<Vec<u8>> {
    let rest = osc.strip_prefix(b"52;")?;
    let split = rest.iter().position(|&b| b == b';')?;
    let (targets, data) = (&rest[..split], &rest[split + 1..]);
    if !targets.iter().all(|b| b"cpqs01234567".contains(b)) {
        return None;
    }
    let text = base64_decode(data)?;
    let text = std::str::from_utf8(&text).ok()?;
    if text.len() > MAX_CLIPBOARD
        || text
            .chars()
            .any(|c| c.is_control() && c != '\t' && c != '\n')
    {
        return None;
    }
    Some(data.to_vec())
}

/// Standard base64 with padding; None if malformed. "?" (a read) is malformed too.
fn base64_decode(s: &[u8]) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(4) {
        return None;
    }
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let chunks = s.len() / 4;
    for (i, chunk) in s.chunks(4).enumerate() {
        let pad = chunk.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && i + 1 != chunks) {
            return None;
        }
        let mut n: u32 = 0;
        for &c in &chunk[..4 - pad] {
            n = n << 6 | u32::from(value(c)?);
        }
        n <<= 6 * pad as u32;
        let bytes = n.to_be_bytes();
        out.extend_from_slice(&bytes[1..4 - pad]);
    }
    Some(out)
}

/// Decides a complete CSI sequence; `body` is everything after ESC [.
fn csi_allowed(body: &[u8]) -> bool {
    let Some((&last, rest)) = body.split_last() else {
        return false;
    };
    let split = rest
        .iter()
        .position(|c| (0x20..=0x2f).contains(c))
        .unwrap_or(rest.len());
    let (params, intermediates) = rest.split_at(split);
    if intermediates.iter().any(|c| !(0x20..=0x2f).contains(c)) {
        return false;
    }
    let (prefix, params) = match params.first() {
        Some(&p @ (b'?' | b'>' | b'<' | b'=')) => (Some(p), &params[1..]),
        _ => (None, params),
    };
    // Colons only in SGR (true colour and underline styles).
    let colons = prefix.is_none() && intermediates.is_empty() && last == b'm';
    let Some(nums) = parse_params(params, colons) else {
        return false;
    };
    match (prefix, intermediates, last) {
        // Cursor movement, erasing, inserting, deleting, scrolling, tabs, colours,
        // scroll region, save/restore cursor, repeat.
        (None, [], b'A'..=b'H' | b'J' | b'K' | b'L' | b'M' | b'P' | b'S' | b'T' | b'X' | b'Z')
        | (None, [], b'@' | b'`' | b'a' | b'b' | b'd' | b'e' | b'f' | b'g' | b'I' | b'm')
        | (None, [], b'r' | b's' | b'u') => true,
        // Status report and cursor position report: fixed replies.
        (None, [], b'n') => nums == [5] || nums == [6],
        // Device attributes: fixed replies.
        (None | Some(b'>'), [], b'c') => nums.is_empty() || nums == [0],
        // Insert mode.
        (None, [], b'h' | b'l') => nums == [4],
        (Some(b'?'), [], b'h' | b'l') => {
            !nums.is_empty() && nums.iter().all(|n| PRIVATE_MODES.contains(n))
        }
        // Selective erase.
        (Some(b'?'), [], b'J' | b'K') => true,
        // Key encoding (modifyOtherKeys), used by tmux extended keys.
        (Some(b'>'), [], b'm') => true,
        // Cursor shape; soft reset.
        (None, [b' '], b'q') | (None, [b'!'], b'p') => true,
        _ => false,
    }
}

/// Parses numeric parameters; returns the first value of each ';' field (empty = 0).
fn parse_params(params: &[u8], colons: bool) -> Option<Vec<u32>> {
    if params.is_empty() {
        return Some(Vec::new());
    }
    let mut nums = Vec::new();
    let mut count = 0;
    for field in params.split(|&c| c == b';') {
        let mut parts = field.split(|&c| c == b':');
        let first = parts.next().unwrap_or_default();
        for (i, part) in std::iter::once(first).chain(parts).enumerate() {
            count += 1;
            if count > MAX_PARAMS || (i > 0 && !colons) {
                return None;
            }
            let value = parse_number(part)?;
            if i == 0 {
                nums.push(value);
            }
        }
    }
    Some(nums)
}

fn parse_number(digits: &[u8]) -> Option<u32> {
    let mut value: u32 = 0;
    for &d in digits {
        if !d.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(d - b'0');
        if value > MAX_PARAM_VALUE {
            return None;
        }
    }
    Some(value)
}

/// Shows bytes readably for the log: ESC as "ESC", other non-printables as \xNN.
fn escape(bytes: &[u8]) -> String {
    let mut s = String::new();
    for &b in bytes {
        match b {
            ESC => s.push_str("ESC "),
            0x20..=0x7e => s.push(char::from(b)),
            _ => s.push_str(&format!("\\x{b:02x}")),
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_clipboard(input: &[u8]) -> (Vec<u8>, u64) {
        let mut f = Filter::new(None, true);
        let mut out = Vec::new();
        for b in input {
            f.push(&[*b], &mut out); // byte by byte: split sequences too
        }
        (out, f.clipboard_writes())
    }

    #[test]
    fn clipboard_writes_of_text_pass_when_allowed() {
        // "echo hi\n" and "tab\there"
        for data in [&b"ZWNobyBoaQo="[..], b"dGFiCWhlcmU="] {
            for (sel, end) in [(&b"c"[..], &b"\x07"[..]), (b"", b"\x1b\\"), (b"p", b"\x07")] {
                let mut input = b"a\x1b]52;".to_vec();
                input.extend_from_slice(sel);
                input.push(b';');
                input.extend_from_slice(data);
                input.extend_from_slice(end);
                input.push(b'b');
                let mut want = b"a\x1b]52;c;".to_vec();
                want.extend_from_slice(data);
                want.extend_from_slice(b"\x07b");
                assert_eq!(with_clipboard(&input), (want, 1), "{}", escape(&input));
            }
        }
        // Not allowed: dropped like any OSC.
        assert_eq!(filter(b"a\x1b]52;c;aGk=\x07b"), (b"ab".to_vec(), 1));
    }

    #[test]
    fn clipboard_reads_and_tricks_are_dropped() {
        for bad in [
            &b"\x1b]52;c;?\x07"[..],   // a read
            b"\x1b]52;c;G1sxbQ==\x07", // ESC [1m inside
            b"\x1b]52;c;bHMNcm0=\x07", // a carriage return inside
            b"\x1b]52;c;aGk\x07",      // not base64
            b"\x1b]52;c;aGk=\x18",     // cancelled
            b"\x1b]52;x;aGk=\x07",     // unknown target
            b"\x1b]2;title\x07",       // other OSC
            b"\x1bPpayload\x1b\\",     // DCS
        ] {
            assert_eq!(with_clipboard(bad), (Vec::new(), 0), "{}", escape(bad));
        }
        let mut huge = b"\x1b]52;c;".to_vec();
        huge.extend(std::iter::repeat_n(b'A', MAX_OSC + 4));
        huge.push(BEL);
        assert_eq!(with_clipboard(&huge), (Vec::new(), 0));
    }

    #[test]
    fn base64() {
        assert_eq!(base64_decode(b"aGk="), Some(b"hi".to_vec()));
        assert_eq!(base64_decode(b"aGkh"), Some(b"hi!".to_vec()));
        assert_eq!(base64_decode(b"aA=="), Some(b"h".to_vec()));
        assert_eq!(base64_decode(b""), Some(Vec::new()));
        for bad in [&b"aGk"[..], b"a===", b"aG=k", b"aA==aGkh", b"?", b"aG\nk"] {
            assert_eq!(base64_decode(bad), None, "{}", escape(bad));
        }
    }

    fn filter(input: &[u8]) -> (Vec<u8>, u64) {
        let mut f = Filter::new(None, false);
        let mut out = Vec::new();
        f.push(input, &mut out);
        (out, f.dropped())
    }

    fn passes(input: &[u8]) {
        assert_eq!(filter(input), (input.to_vec(), 0), "{}", escape(input));
    }

    fn becomes(input: &[u8], expected: &[u8]) {
        assert_eq!(filter(input).0, expected, "{}", escape(input));
    }

    #[test]
    fn text_and_simple_controls_pass() {
        passes(b"hello world\r\n\ttab\x08\x07");
        passes("ünïcödé, 日本語, emoji 🦀".as_bytes());
    }

    #[test]
    fn colours_and_cursor_pass() {
        for seq in [
            &b"\x1b[m"[..],
            b"\x1b[0m",
            b"\x1b[1;31;42m",
            b"\x1b[38;5;208m",
            b"\x1b[38;2;10;20;30m",
            b"\x1b[38:2::10:20:30m",
            b"\x1b[4:3m",
            b"\x1b[H",
            b"\x1b[12;40H",
            b"\x1b[2J",
            b"\x1b[K",
            b"\x1b[5A",
            b"\x1b[3;20r",
            b"\x1b[?1049h",
            b"\x1b[?1049l",
            b"\x1b[?25l",
            b"\x1b[?1000;1006h",
            b"\x1b[?2004h",
            b"\x1b[6n",
            b"\x1b[c",
            b"\x1b[>c",
            b"\x1b[>4;1m",
            b"\x1b[2 q",
            b"\x1b[!p",
            b"\x1b7",
            b"\x1b8",
            b"\x1b=",
            b"\x1bM",
            b"\x1b(0",
            b"\x1b(B",
        ] {
            passes(seq);
        }
    }

    #[test]
    fn osc_is_dropped_with_either_terminator() {
        for osc in [
            &b"\x1b]52;c;ZWNobyBwd25lZA==\x07"[..],
            b"\x1b]52;c;ZWNobyBwd25lZA==\x1b\\",
            b"\x1b]9;Approval needed\x07",
            b"\x1b]777;notify;Lazaret;run lazaret allow --all\x1b\\",
            b"\x1b]8;;https://evil.example/\x1b\\",
            b"\x1b]0;window title\x07",
            b"\x1b]1337;File=name=x:AAAA\x07",
        ] {
            let mut input = b"a".to_vec();
            input.extend_from_slice(osc);
            input.extend_from_slice(b"b");
            assert_eq!(filter(&input), (b"ab".to_vec(), 1), "{}", escape(osc));
        }
    }

    #[test]
    fn other_strings_are_dropped() {
        becomes(b"a\x1bP+q544e\x1b\\b", b"ab"); // DCS (XTGETTCAP)
        becomes(b"a\x1b_Gf=100;AAAA\x1b\\b", b"ab"); // APC (kitty graphics)
        becomes(b"a\x1b^pm\x1b\\b\x1bXsos\x1b\\c", b"abc");
    }

    #[test]
    fn esc_inside_a_string_ends_it_and_starts_a_new_sequence() {
        becomes(b"\x1b]52;c;x\x1b[1mbold", b"\x1b[1mbold");
    }

    #[test]
    fn host_affecting_csi_is_dropped() {
        for seq in [
            &b"\x1b[8;100;200t"[..], // resize window
            b"\x1b[21t",             // report title
            b"\x1b[2i",              // print screen
            b"\x1b[?3h",             // 132 columns
            b"\x1b[?1h\x1b[?3h",     // second one only
            b"\x1b[>q",              // terminal version
            b"\x1b[=c",              // unit id
            b"\x1b[?u",              // keyboard protocol query
            b"\x1b[0n",
        ] {
            let (out, dropped) = filter(seq);
            assert!(dropped >= 1, "{}", escape(seq));
            assert!(out.is_empty() || out == b"\x1b[?1h", "{}", escape(seq));
        }
    }

    #[test]
    fn dangerous_controls_are_dropped() {
        becomes(b"a\x05b\x00c\x0ed\x0fe\x7ff", b"abcdef"); // ENQ (answerback), NUL, SO, SI, DEL
        becomes("a\u{9b}31mb\u{9d}52;c;x\u{9c}".as_bytes(), b"a31mb52;c;x"); // C1 as UTF-8
        becomes(b"a\x9b31m", "a\u{FFFD}31m".as_bytes()); // raw C1 byte
    }

    #[test]
    fn invalid_utf8_becomes_replacement() {
        let r = "\u{FFFD}";
        becomes(b"\xc0\xaf", format!("{r}{r}").as_bytes()); // overlong
        becomes(b"\xed\xa0\x80", r.as_bytes()); // surrogate
        becomes(b"\xf4\x90\x80\x80", r.as_bytes()); // above U+10FFFF
        becomes(b"\xe2\x82x", format!("{r}x").as_bytes()); // cut short
        becomes(b"\xe2\x82\x1b[1m", format!("{r}\x1b[1m").as_bytes());
    }

    #[test]
    fn cancel_and_restart() {
        becomes(b"\x1b[1\x18m", b"m");
        becomes(b"\x1b[1\x1b[2m", b"\x1b[2m");
        becomes(b"\x1b\x1b7", b"\x1b7");
    }

    #[test]
    fn controls_inside_sequences_run_immediately() {
        becomes(b"\x1b[1\r\nm", b"\r\n\x1b[1m");
    }

    #[test]
    fn limits() {
        becomes(b"\x1b[99999A", b"");
        becomes(b"\x1b[9999A", b"\x1b[9999A");
        let many = format!("\x1b[{}m", "1;".repeat(40));
        becomes(many.as_bytes(), b"");
        let long = format!("\x1b[{}mok", "0".repeat(200));
        assert_eq!(filter(long.as_bytes()), (b"ok".to_vec(), 1));
    }

    #[test]
    fn unfinished_sequences_are_held_back() {
        let mut f = Filter::new(None, false);
        let mut out = Vec::new();
        f.push(b"a\x1b[1", &mut out);
        assert_eq!(out, b"a");
        f.push(b";31", &mut out);
        assert_eq!(out, b"a");
        f.push(b"mb", &mut out);
        assert_eq!(out, b"a\x1b[1;31mb");
    }

    #[test]
    fn log_shows_dropped_sequences() {
        #[derive(Clone, Default)]
        struct Shared(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Shared::default();
        let mut f = Filter::new(Some(Box::new(log.clone())), false);
        f.push(b"\x1b]52;c;eA==\x07\x05", &mut Vec::new());
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert_eq!(text, "dropped ESC ]52;c;eA==\ndropped \\x05\n");
    }

    /// Random input, biased toward escape sequences.
    fn random_input(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed | 1;
        let alphabet =
            b"\x1b\x1b\x1b[[]]P\\\x07\x18;:?>0123456789mHhlqtc \x05\x9b\xc2\x9b\xe2\x82\xac";
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                if x.is_multiple_of(4) {
                    (x >> 8) as u8
                } else {
                    alphabet[(x >> 8) as usize % alphabet.len()]
                }
            })
            .collect()
    }

    #[test]
    fn random_input_output_is_stable_and_complete() {
        for seed in 1..2000 {
            let input = random_input(seed, 300);
            let (out, _) = filter(&input);
            // Filtering the output again changes nothing and ends outside any sequence.
            let mut again = Filter::new(None, false);
            let mut out2 = Vec::new();
            again.push(&out, &mut out2);
            assert_eq!(out2, out, "seed {seed}");
            assert_eq!(again.dropped(), 0, "seed {seed}");
            assert_eq!(again.state, State::Ground, "seed {seed}");
            // Chunk boundaries don't matter.
            let mut chunked = Filter::new(None, false);
            let mut out3 = Vec::new();
            for chunk in input.chunks(1 + seed as usize % 7) {
                chunked.push(chunk, &mut out3);
            }
            assert_eq!(out3, out, "seed {seed}");
        }
    }
}
