//! The base image: built from the embedded scripts in build/, checked against the sha256
//! this lazaret expects, and filed in the cache under its hash.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::{cache, check, disk, downloads, paths, start::say};

/// The base for this architecture (Debian's names for them).
#[cfg(target_arch = "x86_64")]
const PINNED: &str = include_str!("build/base-amd64.sha256");
#[cfg(target_arch = "aarch64")]
const PINNED: &str = include_str!("build/base-arm64.sha256");
#[cfg(target_arch = "x86_64")]
const ARCH: &str = "amd64";
#[cfg(target_arch = "aarch64")]
const ARCH: &str = "arm64";

const SCRIPTS: [(&str, &str); 4] = [
    ("common.sh", include_str!("build/common.sh")),
    ("build-env.sh", include_str!("build/build-env.sh")),
    ("build-base.sh", include_str!("build/build-base.sh")),
    (
        "guest/customize-base.sh",
        include_str!("build/guest/customize-base.sh"),
    ),
];

/// Set to 1 to accept a base that doesn't match the pinned sha256 (when changing the scripts).
const UNPINNED: &str = "LAZARET_UNPINNED_BASE";

pub fn pinned() -> &'static str {
    PINNED.trim()
}

fn unpinned() -> bool {
    std::env::var(UNPINNED).is_ok_and(|v| v == "1")
}

/// The base new machines get: the pinned one; unpinned, the last one built here.
pub fn wanted() -> Result<String, String> {
    if unpinned() {
        cache::current_base()
    } else {
        Ok(pinned().to_string())
    }
}

/// The download of the pinned base, if it has been released.
fn released() -> Option<downloads::Download> {
    downloads::base(pinned())
}

/// Whether this lazaret can get its base without building it.
pub fn needs_no_build() -> bool {
    released().is_some() || cache::base_path(pinned()).is_ok_and(|p| p.is_file())
}

/// Makes sure the wanted base is in the cache: downloaded if released, else built here.
pub fn ensure() -> Result<(), String> {
    if unpinned() {
        if cache::current_base()
            .and_then(|h| cache::base_path(&h))
            .is_ok_and(|p| p.is_file())
        {
            return Ok(());
        }
        return build();
    }
    if cache::base_path(pinned())?.is_file() {
        return set_current(pinned());
    }
    let Some(d) = released() else {
        say(&format!(
            "first, base {}: building it here (takes a few minutes)",
            cache::short(pinned())
        ));
        return build();
    };
    download(&d).map_err(|e| format!("{e}\n  Or build the base here: lazaret setup --build"))
}

fn download(d: &downloads::Download) -> Result<(), String> {
    let gz = downloads::fetch(d)?;
    let filed = cache::base_path(pinned())?;
    let dir = filed.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", paths::tilde(dir)))?;
    let tmp = filed.with_extension(format!("ext4.{}", std::process::id()));
    unpack(&gz, &tmp)?;
    let hash = downloads::sha256_file(&tmp)?;
    if hash != pinned() {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "the downloaded base unpacks to sha256 {hash}, but this lazaret expects {}",
            pinned()
        ));
    }
    fs::rename(&tmp, &filed).map_err(|e| format!("file {}: {e}", paths::tilde(&filed)))?;
    let _ = fs::remove_file(&gz);
    say(&format!(
        "base {}: downloaded and checked",
        cache::short(pinned())
    ));
    set_current(pinned())
}

/// Unpacks a gzipped image, writing only non-zero blocks so it stays sparse.
fn unpack(gz: &Path, dst: &Path) -> Result<(), String> {
    use std::io::Read;
    use std::os::unix::fs::FileExt;

    let what = |e: std::io::Error| format!("write {}: {e}", dst.display());
    let input = fs::File::open(gz).map_err(|e| format!("read {}: {e}", gz.display()))?;
    let mut input = flate2::read::GzDecoder::new(std::io::BufReader::new(input));
    (|| {
        let out = fs::File::create(dst).map_err(what)?;
        let mut buf = vec![0u8; 64 << 10];
        let mut at = 0u64;
        loop {
            // Fill the whole block, so zero blocks line up.
            let mut n = 0;
            while n < buf.len() {
                match input.read(&mut buf[n..]) {
                    Ok(0) => break,
                    Ok(k) => n += k,
                    Err(e) => return Err(format!("unpack {}: {e}", gz.display())),
                }
            }
            if n == 0 {
                break;
            }
            if buf[..n].iter().any(|&b| b != 0) {
                out.write_all_at(&buf[..n], at).map_err(what)?;
            }
            at += n as u64;
        }
        out.set_len(at).map_err(what)?;
        out.sync_all().map_err(what)
    })()
    .inspect_err(|_| {
        let _ = fs::remove_file(dst);
    })
}

/// Where released bases live: a GitHub release per base, tagged base-<arch>-<short hash>.
const RELEASES: &str = "https://github.com/dusanx/lazaret/releases/download";

/// For a release: writes the pinned base, gzipped, into `dir` and prints its downloads.txt
/// line. The same base gives the same bytes on every machine.
pub fn pack(dir: &Path) -> Result<(), String> {
    use std::io::Write;

    let base = cache::base_path(pinned())?;
    if downloads::sha256_file(&base).ok().as_deref() != Some(pinned()) {
        return Err(format!(
            "base {} is not in the cache; run 'lazaret setup' first",
            cache::short(pinned())
        ));
    }
    // A listed base keeps its released name (older ones have no arch in it).
    let (name, url) = match released() {
        Some(d) => (d.name.to_string(), d.url().to_string()),
        None => {
            let name = format!("{}{ARCH}-{}.ext4.gz", downloads::BASE, pinned());
            let tag = format!("base-{ARCH}-{}", cache::short(pinned()));
            (name.clone(), format!("{RELEASES}/{tag}/{name}"))
        }
    };
    let out = dir.join(&name);
    let tmp = dir.join(format!("{name}.{}", std::process::id()));
    let what = |e: std::io::Error| format!("write {}: {e}", tmp.display());
    let written = (|| {
        fs::create_dir_all(dir).map_err(what)?;
        let mut input = fs::File::open(&base).map_err(what)?;
        let file = std::io::BufWriter::new(fs::File::create(&tmp).map_err(what)?);
        // No name and time 0 in the header: only the content decides the bytes.
        let mut gz = flate2::GzBuilder::new().write(file, flate2::Compression::best());
        std::io::copy(&mut input, &mut gz).map_err(what)?;
        gz.finish()
            .and_then(|mut f| f.flush())
            .and_then(|()| fs::rename(&tmp, &out))
            .map_err(what)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written?;
    let sha = downloads::sha256_file(&out)?;
    out!("{name} {sha} {url}");
    Ok(())
}

/// Builds the base from the embedded scripts, checks it, files it and makes it current.
pub fn build() -> Result<(), String> {
    if cfg!(target_os = "macos") {
        return Err(format!(
            "base {} has to be downloaded: building it needs Linux (user namespaces)",
            cache::short(pinned())
        ));
    }
    check::ready_to_build()?;
    downloads::fetch(&downloads::pinned(downloads::DEBIAN_ROOTFS))?;
    let cache = paths::cache_dir()?;
    let dir = cache.join("scripts");
    write_scripts(&dir)?;
    let built = run(&dir, &["build-base.sh"]);
    if std::env::var("LAZARET_KEEP_BUILDENV").is_ok_and(|v| v == "1") {
        say("keeping the build environment (LAZARET_KEEP_BUILDENV=1)");
    } else {
        // Its files belong to mapped user ids, so the scripts remove it in a namespace.
        run(
            &dir,
            &[
                "-c",
                "source \"$0\"; remove_tree \"$BUILDENV\"",
                "./common.sh",
            ],
        )?;
    }
    built?;
    let image = cache.join("out/base.ext4");
    let hash = downloads::sha256_file(&image)?;
    if hash == pinned() {
        say(&format!(
            "base {}: matches the base this lazaret expects",
            cache::short(&hash)
        ));
    } else if unpinned() {
        say(&format!(
            "base {}: differs from the pinned {} (accepted: {UNPINNED}=1)",
            cache::short(&hash),
            cache::short(pinned())
        ));
    } else {
        return Err(format!(
            "the base built here has sha256 {hash}, but this lazaret expects {}. The build \
             should give the same bytes everywhere: please report this. The image is in {}.",
            pinned(),
            paths::tilde(&image)
        ));
    }
    let filed = cache::base_path(&hash)?;
    if !filed.is_file() {
        let tmp = filed.with_extension(format!("ext4.{}", std::process::id()));
        fs::create_dir_all(filed.parent().unwrap_or(Path::new(".")))
            .map_err(|e| format!("create {}: {e}", paths::tilde(&filed)))?;
        if fs::hard_link(&image, &tmp).is_err() {
            disk::copy_sparse(&image, &tmp, 0o444)?;
        }
        fs::rename(&tmp, &filed).map_err(|e| format!("file {}: {e}", paths::tilde(&filed)))?;
    }
    set_current(&hash)
}

fn write_scripts(dir: &Path) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("write {}: {e}", dir.display());
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir.join("guest")).map_err(fail)?;
    for (name, text) in SCRIPTS {
        fs::write(dir.join(name), text).map_err(fail)?;
    }
    Ok(())
}

fn run(dir: &Path, args: &[&str]) -> Result<(), String> {
    let status = Command::new("bash")
        .args(args)
        .current_dir(dir)
        .env("LAZARET_CACHE", paths::cache_dir()?)
        .status()
        .map_err(|e| format!("run bash: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("building the base image failed (see above)".into())
    }
}

fn set_current(hash: &str) -> Result<(), String> {
    if cache::current_base().is_ok_and(|h| h == hash) {
        return Ok(());
    }
    let path = paths::cache_dir()?.join("bases/current");
    let tmp = path.with_extension("new");
    fs::write(&tmp, format!("{hash}\n"))
        .and_then(|()| fs::rename(&tmp, &path))
        .map_err(|e| format!("write {}: {e}", paths::tilde(&path)))?;
    say(&format!("new machines now get base {}", cache::short(hash)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_is_a_hash() {
        assert!(cache::valid_hash(pinned()));
    }

    #[test]
    fn unpack_keeps_holes() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("lazaret-unpack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Data, zeros, data, and an odd tail. Gaps of 20 MiB: APFS fills gaps under 16 MiB.
        let mut data = vec![0u8; (40 << 20) + 7];
        data[..5].copy_from_slice(b"start");
        data[20 << 20..(20 << 20) + 3].copy_from_slice(b"mid");
        *data.last_mut().unwrap() = b'!';
        let gz = dir.join("x.gz");
        let mut w = flate2::write::GzEncoder::new(
            fs::File::create(&gz).unwrap(),
            flate2::Compression::fast(),
        );
        w.write_all(&data).unwrap();
        w.finish().unwrap();
        let out = dir.join("x");
        unpack(&gz, &out).unwrap();
        assert_eq!(fs::read(&out).unwrap(), data);
        assert!(disk::allocated(&out).unwrap() < 1 << 20);
        assert!(unpack(&dir.join("missing.gz"), &out).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
