//! Paths inside a map: relative, '/'-separated bytes, checked strictly.

/// Longest path accepted, in bytes (Linux PATH_MAX less room for temporary names).
pub const MAX_PATH: usize = 3800;
const MAX_NAME: usize = 255;
/// Prefix of the temporary names used while writing; never synced.
pub const TEMP_PREFIX: &[u8] = b".lazaret-tmp.";
pub const CONFLICT_SUFFIX: &str = ".lazaret-conflict";

/// A file name that may appear in a map.
pub fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != b"."
        && name != b".."
        && !name.contains(&b'/')
        && !name.contains(&0)
}

/// A relative path inside a map: names joined by single '/'.
pub fn valid(path: &[u8]) -> bool {
    path.len() <= MAX_PATH && path.split(|&b| b == b'/').all(valid_name)
}

/// Our own temporary files, skipped by scans on both sides.
pub fn is_temp(name: &[u8]) -> bool {
    name.starts_with(TEMP_PREFIX)
}

pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        return name.to_vec();
    }
    let mut p = Vec::with_capacity(dir.len() + 1 + name.len());
    p.extend_from_slice(dir);
    p.push(b'/');
    p.extend_from_slice(name);
    p
}

/// The parent directory ("" for the map root) and the last name.
pub fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (b"", path),
    }
}

/// True if `path` is `dir` or inside it ("" contains everything).
pub fn within(path: &[u8], dir: &[u8]) -> bool {
    dir.is_empty() || path == dir || (path.starts_with(dir) && path.get(dir.len()) == Some(&b'/'))
}

/// Shows a path for people: bytes that are not printable ASCII are escaped.
pub fn show(path: &[u8]) -> String {
    let mut s = String::new();
    for &b in path {
        if (0x20..0x7f).contains(&b) && b != b'\\' {
            s.push(b as char);
        } else {
            s.push_str(&format!("\\x{b:02x}"));
        }
    }
    s
}

/// Protected paths. A pattern like "a/b/c" matches at any depth and protects c, file or folder,
/// and everything in it; a and b can't be swapped for a link or a file that would point it
/// somewhere else.
#[derive(Debug, Clone, Default)]
pub struct Protect(Vec<Vec<Vec<u8>>>);

impl Protect {
    pub fn new(patterns: &[String]) -> Result<Protect, String> {
        let mut out = Vec::new();
        for p in patterns {
            let p = p.trim_matches('/');
            if !valid(p.as_bytes()) {
                return Err(format!("protect: not a relative path: {p:?}"));
            }
            out.push(
                p.as_bytes()
                    .split(|&b| b == b'/')
                    .map(<[u8]>::to_vec)
                    .collect(),
            );
        }
        Ok(Protect(out))
    }

    /// The patterns as written, for showing.
    pub fn patterns(&self) -> Vec<String> {
        self.0
            .iter()
            .map(|p| String::from_utf8_lossy(&p.join(&b'/')).into_owned())
            .collect()
    }

    /// Is a file or symlink at `path` protected? Directories never are.
    pub fn holds(&self, path: &[u8]) -> bool {
        let names: Vec<&[u8]> = path.split(|&b| b == b'/').collect();
        self.0.iter().any(|pat| {
            (0..names.len()).any(|start| {
                let rest = &names[start..];
                rest.iter().zip(pat).all(|(a, b)| *a == b.as_slice())
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        for ok in [&b"a"[..], b"a/b", b".git/config", b"x y", b"\xff"] {
            assert!(valid(ok), "{ok:?}");
        }
        for bad in [
            &b""[..],
            b"/a",
            b"a/",
            b"a//b",
            b"..",
            b"a/../b",
            b"./a",
            b"a\0b",
        ] {
            assert!(!valid(bad), "{bad:?}");
        }
        assert!(!valid(&[b'a'; 256]));
        assert!(!valid(&vec![b'a'; MAX_PATH + 1]));
        assert_eq!(split(b"a/b/c"), (&b"a/b"[..], &b"c"[..]));
        assert_eq!(split(b"c"), (&b""[..], &b"c"[..]));
        assert!(within(b"a/b", b"a") && within(b"a", b"a") && !within(b"ab", b"a"));
        assert_eq!(show(b"a\x1b\\"), "a\\x1b\\x5c");
    }

    #[test]
    fn protect() {
        let p = Protect::new(&[".git/config".into(), ".git/hooks".into()]).unwrap();
        assert!(p.holds(b".git/config"));
        assert!(p.holds(b".git/hooks/pre-commit"));
        assert!(p.holds(b"sub/.git/hooks/x"));
        assert!(p.holds(b".git/hooks"), "hooks as a symlink");
        assert!(p.holds(b".git"), ".git as a file or symlink");
        assert!(p.holds(b"a/.git"));
        assert!(!p.holds(b".git/objects/ab/cd"));
        assert!(!p.holds(b"git/config"));
        assert!(!p.holds(b".gitignore"));
        assert!(Protect::new(&["../x".into()]).is_err());
        assert!(!Protect::new(&[]).unwrap().holds(b".git"));
    }
}
