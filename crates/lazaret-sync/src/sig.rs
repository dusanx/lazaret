//! What a file, symlink or directory is, compared across host and guest.

use std::hash::Hasher;
use std::io::{self, Read};

/// The same content gives the same Sig on both sides. Not a security check: the guest may
/// write any file in a map anyway; it only tells changes and conflicts apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sig {
    File {
        exec: bool,
        size: u64,
        hash: [u8; 16],
    },
    Link {
        hash: [u8; 16],
    },
    Dir,
}

impl Sig {
    pub fn is_dir(&self) -> bool {
        matches!(self, Sig::Dir)
    }
}

/// 128-bit content hash: two SipHash-2-4 with fixed keys.
pub struct Hash {
    a: SipHasher,
    b: SipHasher,
    pub len: u64,
}

#[allow(deprecated)]
type SipHasher = std::hash::SipHasher;

impl Hash {
    #[allow(deprecated)]
    pub fn new() -> Hash {
        Hash {
            a: SipHasher::new_with_keys(0x6c61_7a61_7265_7431, 0x7379_6e63_2d61_2d31),
            b: SipHasher::new_with_keys(0x6c61_7a61_7265_7432, 0x7379_6e63_2d62_2d32),
            len: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.a.write(data);
        self.b.write(data);
        self.len += data.len() as u64;
    }

    pub fn finish(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[..8].copy_from_slice(&self.a.finish().to_le_bytes());
        out[8..].copy_from_slice(&self.b.finish().to_le_bytes());
        out
    }
}

impl Default for Hash {
    fn default() -> Self {
        Hash::new()
    }
}

pub fn of_bytes(data: &[u8]) -> [u8; 16] {
    let mut h = Hash::new();
    h.update(data);
    h.finish()
}

/// Hashes everything `r` gives; returns the hash and the length.
pub fn of_reader(r: &mut impl Read) -> io::Result<([u8; 16], u64)> {
    let mut h = Hash::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok((h.finish(), h.len)),
            Ok(n) => h.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_do_not_matter() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let mut h = Hash::new();
        for c in data.chunks(1000) {
            h.update(c);
        }
        assert_eq!(h.finish(), of_bytes(&data));
        assert_eq!(
            of_reader(&mut &data[..]).unwrap(),
            (of_bytes(&data), 200_000)
        );
        assert_ne!(of_bytes(b"a"), of_bytes(b"b"));
        // Fixed forever: host and guest builds must agree.
        let known = [
            0x66, 0xa2, 0xfd, 0xef, 0xd8, 0xf6, 0x74, 0xdd, 0x25, 0x9a, 0x88, 0xe9, 0xe5, 0x33,
            0xd4, 0x1c,
        ];
        assert_eq!(of_bytes(b"lazaret"), known);
    }
}
