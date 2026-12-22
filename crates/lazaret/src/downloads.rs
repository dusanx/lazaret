//! The pinned downloads (downloads.txt, compiled in): fetched with curl into the cache and
//! used only when their sha256 matches.

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::cache::{HYPERVISOR_FILE, KERNEL_FILE};
use crate::paths;

const LIST: &str = include_str!("downloads.txt");

pub const HYPERVISOR: &str = "cloud-hypervisor-";
#[cfg(target_arch = "x86_64")]
pub const KERNEL: &str = "ch-vmlinux-x86_64-";
#[cfg(target_arch = "aarch64")]
pub const KERNEL: &str = "ch-Image-arm64-";
#[cfg(target_arch = "x86_64")]
pub const DEBIAN_ROOTFS: &str = "debian-trixie-amd64-";
#[cfg(target_arch = "aarch64")]
pub const DEBIAN_ROOTFS: &str = "debian-trixie-arm64-";
/// The released base images, gzipped: names hold the sha256 of the unpacked image.
pub const BASE: &str = "lazaret-base-";

const REGISTRY: &str = "https://registry-1.docker.io/v2/";

pub struct Download {
    pub name: &'static str,
    sha256: &'static str,
    /// Tried in order: the first, then mirrors.
    urls: Vec<&'static str>,
}

impl Download {
    pub fn url(&self) -> &'static str {
        self.urls[0]
    }
}

fn list() -> Vec<Download> {
    parse(LIST)
}

fn parse(text: &'static str) -> Vec<Download> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            assert!(f.len() >= 3, "downloads.txt: bad line {l}");
            Download {
                name: f[0],
                sha256: f[1],
                urls: f[2..].to_vec(),
            }
        })
        .collect()
}

/// The one download whose name starts with `prefix`, if listed.
pub fn find(prefix: &str) -> Option<Download> {
    let mut found = list().into_iter().filter(|d| d.name.starts_with(prefix));
    let d = found.next();
    assert!(
        found.next().is_none(),
        "downloads.txt: two entries for {prefix}"
    );
    d
}

/// The released base with this sha256 (one per architecture), if listed.
pub fn base(hash: &str) -> Option<Download> {
    list()
        .into_iter()
        .find(|d| d.name.starts_with(BASE) && d.name.contains(hash))
}

pub fn pinned(prefix: &str) -> Download {
    find(prefix).expect("downloads.txt: missing entry")
}

/// Puts the hypervisor and kernel in place only if one is missing.
pub fn runtime_if_missing() -> Result<(), String> {
    let dir = paths::cache_dir()?.join("runtime");
    if [HYPERVISOR_FILE, KERNEL_FILE]
        .iter()
        .all(|f| dir.join(f).is_file())
    {
        // The signed copy follows this lazaret.
        #[cfg(target_os = "macos")]
        crate::vz::install(&dir)?;
        return Ok(());
    }
    crate::start::say("first, the pinned hypervisor and kernel (lazaret setup)");
    runtime()
}

/// The file in the cache, downloaded first if missing or not matching.
pub fn fetch(d: &Download) -> Result<PathBuf, String> {
    let dir = paths::cache_dir()?.join("downloads");
    let path = dir.join(d.name);
    if sha256_file(&path).is_ok_and(|s| s == d.sha256) {
        return Ok(path);
    }
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    crate::start::say(&format!("downloading {}", d.name));
    let part = dir.join(format!("{}.part.{}", d.name, std::process::id()));
    let mut errors = Vec::new();
    for url in &d.urls {
        match fetch_from(d, url, &part) {
            Ok(()) => {
                let mode = if d.name.starts_with(HYPERVISOR) {
                    0o755
                } else {
                    0o644
                };
                return fs::set_permissions(&part, fs::Permissions::from_mode(mode))
                    .and_then(|()| fs::rename(&part, &path))
                    .map(|()| path.clone())
                    .map_err(|e| format!("save {}: {e}", path.display()));
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                if d.urls.len() > 1 {
                    crate::start::say(&format!("{url}: {e}"));
                }
                errors.push(format!("{url}: {e}"));
            }
        }
    }
    if errors.iter().any(|e| e.contains("pinned sha256")) {
        Err(format!(
            "{} does not match its pinned sha256; refusing to use it.\n  URL: {}\n  A broken \
             download or a changed upstream file. Try again; if it persists, please report it.",
            d.name,
            d.urls.join("\n  or:  ")
        ))
    } else {
        Err(format!(
            "{} could not be downloaded ({}); check your internet connection and try again",
            d.name,
            errors.join("; ")
        ))
    }
}

/// One attempt from one URL into `part`, checked against the pinned sha256.
fn fetch_from(d: &Download, url: &str, part: &Path) -> Result<(), String> {
    let mut curl = Command::new("curl");
    curl.args(["-fL", "--retry", "3", "--progress-bar"]).args([
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
    ]);
    if let Some(token) = registry_token(url)? {
        // curl drops this header when the registry redirects to its storage.
        curl.arg("-H").arg(format!("Authorization: Bearer {token}"));
    }
    let status = curl
        .arg("-o")
        .arg(part)
        .arg(url)
        .status()
        .map_err(|e| format!("run curl: {e} (see 'lazaret check')"))?;
    if !status.success() {
        return Err("download failed".into());
    }
    if sha256_file(part)? != d.sha256 {
        return Err("does not match its pinned sha256".into());
    }
    Ok(())
}

/// Docker Hub serves even public blobs only with a token, which anyone can get.
fn registry_token(url: &str) -> Result<Option<String>, String> {
    let Some(repo) = url
        .strip_prefix(REGISTRY)
        .and_then(|r| r.split_once("/blobs/"))
        .map(|(repo, _)| repo)
    else {
        return Ok(None);
    };
    let out = Command::new("curl")
        .args(["-fsS", "--retry", "3", "--proto", "=https"])
        .arg(format!(
            "https://auth.docker.io/token?service=registry.docker.io&scope=repository:{repo}:pull"
        ))
        .output()
        .map_err(|e| format!("run curl: {e} (see 'lazaret check')"))?;
    let body = String::from_utf8_lossy(&out.stdout);
    match token_from(&body) {
        Some(t) if out.status.success() => Ok(Some(t.to_string())),
        _ => Err(format!("no access token from auth.docker.io for {repo}")),
    }
}

fn token_from(json: &str) -> Option<&str> {
    let rest = &json[json.find("\"token\"")? + 7..];
    let rest = &rest[rest.find('"')? + 1..];
    let t = &rest[..rest.find('"')?];
    (!t.is_empty()).then_some(t)
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let fail = |e: std::io::Error| format!("read {}: {e}", path.display());
    let mut f = fs::File::open(path).map_err(fail)?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(fail)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(ctx
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// What machines need to run: the hypervisor and kernel, in runtime/.
pub fn runtime() -> Result<(), String> {
    let dir = paths::cache_dir()?.join("runtime");
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    #[cfg(target_os = "linux")]
    place(&dir, HYPERVISOR, HYPERVISOR_FILE)?;
    #[cfg(target_os = "macos")]
    crate::vz::install(&dir)?;
    place(&dir, KERNEL, KERNEL_FILE)
}

/// The pinned download `prefix` as `dir/name`.
fn place(dir: &Path, prefix: &str, name: &str) -> Result<(), String> {
    let src = fetch(&pinned(prefix))?;
    let dst = dir.join(name);
    if sha256_file(&dst).ok() == sha256_file(&src).ok() {
        return Ok(());
    }
    let tmp = dir.join(format!("{name}.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    fs::hard_link(&src, &tmp)
        .or_else(|_| fs::copy(&src, &tmp).map(|_| ()))
        .and_then(|()| fs::rename(&tmp, &dst))
        .map_err(|e| format!("put {} in place: {e}", dst.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list() {
        for d in list() {
            assert!(crate::cache::valid_hash(d.sha256), "{}", d.name);
            assert!(
                d.urls.iter().all(|u| u.starts_with("https://")),
                "{}",
                d.name
            );
        }
        for prefix in [HYPERVISOR, KERNEL, DEBIAN_ROOTFS] {
            pinned(prefix);
        }
        let pins = [
            include_str!("build/base-amd64.sha256").trim(),
            include_str!("build/base-arm64.sha256").trim(),
        ];
        for d in list().iter().filter(|d| d.name.starts_with(BASE)) {
            assert!(
                pins.iter().any(|p| d.name.contains(p)),
                "{} is not pinned",
                d.name
            );
        }
    }

    #[test]
    fn mirrors() {
        let l = parse("# comment\n\nf-1 abc https://a/f https://b/f\ng-1 def https://c/g\n");
        assert_eq!(l[0].urls, ["https://a/f", "https://b/f"]);
        assert_eq!(l[1].urls, ["https://c/g"]);
    }

    #[test]
    fn registry_tokens() {
        assert_eq!(
            token_from(r#"{"token": "abc.def", "access_token": "x"}"#),
            Some("abc.def")
        );
        assert_eq!(token_from(r#"{"error": "no"}"#), None);
        assert_eq!(registry_token("https://example.com/f").unwrap(), None);
    }

    #[test]
    fn hashing() {
        let p = std::env::temp_dir().join(format!("lazaret-sha-{}", std::process::id()));
        fs::write(&p, b"abc").unwrap();
        assert_eq!(
            sha256_file(&p).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = fs::remove_file(&p);
    }
}
