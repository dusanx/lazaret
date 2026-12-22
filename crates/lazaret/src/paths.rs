//! Where things live: the build cache (runtime files and bases), machines, and the
//! runtime directory for sockets.

use std::env;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

pub fn home() -> Result<PathBuf, String> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| "HOME is not set".into())
}

/// An XDG base directory variable, if set to an absolute path (relative ones are ignored).
fn xdg(var: &str) -> Option<PathBuf> {
    env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Downloads, built images, runtime files and bases (what 'lazaret setup' produces).
pub fn cache_dir() -> Result<PathBuf, String> {
    if let Some(dir) = xdg("LAZARET_CACHE") {
        return Ok(dir);
    }
    Ok(xdg("XDG_CACHE_HOME")
        .unwrap_or(home()?.join(".cache"))
        .join("lazaret"))
}

/// Named machines and the list of machines kept elsewhere.
pub fn data_dir() -> Result<PathBuf, String> {
    Ok(xdg("XDG_DATA_HOME")
        .unwrap_or(home()?.join(".local/share"))
        .join("lazaret"))
}

/// Settings that belong to the host user, such as the secrets file.
pub fn config_dir() -> Result<PathBuf, String> {
    Ok(xdg("XDG_CONFIG_HOME")
        .unwrap_or(home()?.join(".config"))
        .join("lazaret"))
}

/// Longest Unix socket path: sun_path less its closing NUL.
#[cfg(target_os = "macos")]
pub const SOCKET_PATH_MAX: usize = 103;
#[cfg(not(target_os = "macos"))]
pub const SOCKET_PATH_MAX: usize = 107;

/// A private directory for sockets of running machines: short paths, removed at reboot.
pub fn runtime_dir() -> Result<PathBuf, String> {
    let dir = match xdg("XDG_RUNTIME_DIR") {
        Some(dir) => dir.join("lazaret"),
        None => PathBuf::from(format!(
            "/tmp/lazaret-{}",
            rustix::process::getuid().as_raw()
        )),
    };
    private_dir(&dir)?;
    Ok(dir)
}

/// Creates `dir` (mode 0700) if needed, and checks that it is ours and private.
pub fn private_dir(dir: &Path) -> Result<(), String> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create {}: {e}", dir.display())),
    }
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let uid = rustix::process::getuid().as_raw();
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{} must be a directory owned by you with mode 0700",
            dir.display()
        ));
    }
    Ok(())
}

/// `~` and `~/...` expanded; other paths unchanged.
pub fn expand_tilde(path: &str) -> Result<PathBuf, String> {
    if path == "~" {
        return home();
    }
    match path.strip_prefix("~/") {
        Some(rest) => Ok(home()?.join(rest)),
        None if path.starts_with('~') => Err(format!(
            "{path:?}: only ~ and ~/ are understood; write the full path"
        )),
        None => Ok(PathBuf::from(path)),
    }
}

/// `path` with the home directory shown as `~`, for display.
pub fn tilde(path: &Path) -> String {
    if let Ok(home) = home()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return if rest.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", rest.display())
        };
    }
    path.display().to_string()
}

/// `path` made absolute and cleaned of `.` and `..`, without following symlinks.
pub fn absolute(path: &Path) -> Result<PathBuf, String> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map_err(|e| format!("current directory: {e}"))?
            .join(path)
    };
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    Ok(out)
}
